//! The agent's patches, as diffs. Its format has no line numbers, so the
//! ones the diff view needs are made up here and never shown. A patch that
//! cannot be shown whole this way is not shown this way at all: the user may
//! be about to allow it.

use gpui_kit::SharedString;
use gpui_kit::component::diff::DiffFile;

/// What a patch does to one file.
pub struct FilePatch {
    pub path: SharedString,
    pub what: What,
    pub added: usize,
    pub removed: usize,
    /// In how many places its lines are.
    pub places: usize,
    /// Its lines, unless there are none to show.
    pub diff: Option<DiffFile>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum What {
    Added,
    Deleted,
    Changed,
    Moved(SharedString),
}

impl What {
    /// In a word, what happened to the file itself.
    pub fn told(&self) -> Option<&'static str> {
        match self {
            Self::Added => Some("New"),
            Self::Deleted => Some("Deleted"),
            Self::Moved(_) => Some("Renamed"),
            Self::Changed => None,
        }
    }
}

/// One place in a file, and the line that says where it is.
#[derive(Default)]
struct Place<'a> {
    after: &'a str,
    lines: Vec<(char, &'a str)>,
}

/// What `patch` does, file by file, or none if any of it would be left out.
pub fn files(patch: &str) -> Option<Vec<FilePatch>> {
    let mut lines = patch.trim().lines().peekable();
    (lines.next()?.trim() == "*** Begin Patch").then_some(())?;
    let mut files = Vec::new();
    while let Some(line) = lines.next() {
        if line.trim() == "*** End Patch" {
            let all: Vec<&str> = files
                .iter()
                .flat_map(|file: &FilePatch| match &file.what {
                    What::Moved(to) => [Some(&*file.path), Some(&**to)],
                    _ => [Some(&*file.path), None],
                })
                .flatten()
                .collect();
            // The same files as the tool itself would change.
            let same = runner_core::patch::files(patch).is_ok_and(|files| files == all);
            return (lines.next().is_none() && same).then_some(files);
        }
        if line.trim().is_empty() {
            continue;
        }
        let mut places = Vec::new();
        let (path, what) = if let Some(path) = line.strip_prefix("*** Delete File: ") {
            (path, What::Deleted)
        } else if let Some(path) = line.strip_prefix("*** Add File: ") {
            let mut place = Place::default();
            while let Some(line) = lines.next_if(|line| !line.starts_with("*** ")) {
                place.lines.push(('+', line.strip_prefix('+')?));
            }
            places.push(place);
            (path, What::Added)
        } else {
            let path = line.strip_prefix("*** Update File: ")?;
            let to = lines
                .next_if(|line| line.starts_with("*** Move to: "))
                .map(|line| line["*** Move to: ".len()..].trim().to_owned());
            while let Some(line) =
                lines.next_if(|line| !line.starts_with("*** ") || line.trim() == "*** End of File")
            {
                if line.trim() == "*** End of File" {
                    continue;
                }
                if let Some(after) = line.strip_prefix("@@") {
                    places.push(Place {
                        after: after.trim(),
                        lines: Vec::new(),
                    });
                    continue;
                }
                if places.is_empty() {
                    places.push(Place::default());
                }
                let mut text = line.chars();
                places.last_mut()?.lines.push(match text.next() {
                    None => (' ', ""),
                    Some(sign @ (' ' | '+' | '-')) => (sign, text.as_str()),
                    Some(_) => return None,
                });
            }
            (path, to.map_or(What::Changed, |to| What::Moved(to.into())))
        };
        files.push(FilePatch::new(path.trim(), what, &places)?);
    }
    None
}

impl FilePatch {
    fn new(path: &str, what: What, places: &[Place]) -> Option<Self> {
        let count = |sign: char| {
            let lines = places.iter().flat_map(|place| &place.lines);
            lines.filter(|(is, _)| *is == sign).count()
        };
        let (added, removed) = (count('+'), count('-'));
        let mut text = match what {
            What::Added => "--- /dev/null\n+++ b/file\n".to_owned(),
            _ => "--- a/file\n+++ b/file\n".to_owned(),
        };
        let (mut old, mut new, mut shown, mut shown_places) = (1, 1, 0, 0);
        for place in places {
            // The line it comes after is part of what the patch says.
            let after = (!place.after.is_empty()).then(|| format!("@@ {}", place.after));
            let lines: Vec<(char, &str)> = after
                .iter()
                .map(|after| (' ', after.as_str()))
                .chain(place.lines.iter().copied())
                .collect();
            if lines.is_empty() {
                continue;
            }
            let olds = lines.iter().filter(|(sign, _)| *sign != '+').count();
            let news = lines.iter().filter(|(sign, _)| *sign != '-').count();
            let from = |start: usize, count: usize| if count == 0 { start - 1 } else { start };
            text += &format!(
                "@@ -{},{olds} +{},{news} @@\n",
                from(old, olds),
                from(new, news)
            );
            for (sign, line) in &lines {
                text.push(*sign);
                text.push_str(line);
                text.push('\n');
            }
            // Apart from the next one, so they are not joined.
            old += olds + 10;
            new += news + 10;
            shown += lines.len();
            shown_places += 1;
        }
        let diff = match shown {
            0 => None,
            _ => {
                let [file] = DiffFile::parse(&text).ok()?.try_into().ok()?;
                let whole = file.source_lines().count() == shown
                    && (file.additions(), file.deletions()) == (added, removed);
                whole.then_some(())?;
                Some(file.with_language(language(path)))
            }
        };
        Some(Self {
            path: path.to_owned().into(),
            what,
            added,
            removed,
            places: shown_places,
            diff,
        })
    }
}

/// The name to color a file's code by: its extension, or its own name.
pub(crate) fn language(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit('.').next().unwrap_or(name).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(file: &FilePatch) -> Vec<String> {
        let diff = file.diff.as_ref().unwrap();
        diff.source_lines()
            .map(|(_, line)| line.to_string())
            .collect()
    }

    #[test]
    fn every_line_of_a_patch_is_shown() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@ fn one\n a\n-b\n+c\n\n@@\n d\n+e\n\
                     *** End of File\n*** Add File: new file.md\n+one\n+\n*** Delete File: gone\n\
                     *** Update File: old\n*** Move to: new\n@@\n-- x\n+++ y\n*** End Patch";
        let files = files(patch).unwrap();
        let [changed, added, deleted, moved] = &files[..] else {
            panic!("{} files", files.len());
        };
        assert_eq!(shown(changed), ["@@ fn one", "a", "b", "c", "", "d", "e"]);
        assert_eq!((changed.added, changed.removed), (2, 1));
        assert_eq!(changed.places, 2);
        assert_eq!((&*added.path, &added.what), ("new file.md", &What::Added));
        assert_eq!(shown(added), ["one", ""]);
        assert_eq!(deleted.what, What::Deleted);
        assert!(deleted.diff.is_none());
        assert_eq!(moved.what, What::Moved("new".into()));
        assert_eq!(shown(moved), ["- x", "++ y"]);
    }

    /// The text itself is shown instead.
    #[test]
    fn a_patch_that_cannot_be_shown_whole_is_not_shown_as_a_diff() {
        for patch in [
            "",
            "nothing like it",
            "*** Begin Patch\n*** Update File: a\n@@\n-b\n+c",
            "*** Begin Patch\n*** Update File: a\n@@\nno sign\n*** End Patch",
            "*** Begin Patch\n*** Add File: a\nno sign\n*** End Patch",
            "*** Begin Patch\n*** Rename File: a\n*** End Patch",
            "*** Begin Patch\n*** Delete File: a\n*** End Patch\n*** Delete File: b",
        ] {
            assert!(files(patch).is_none(), "{patch}");
        }
    }
}
