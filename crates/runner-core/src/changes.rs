//! What a run changed in its files, from where it started to now, as Git
//! tells it: the same on this Mac and in the cloud. And how one part of a
//! file goes back to what it was.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::sandbox::real;
use crate::tools::visible;

/// What a patch of one file over this many bytes is too large to show.
pub const MOST: usize = 1 << 20;

/// All a run changed, whoever made the changes: its patches, its commands and
/// its commits, and anyone else at work in the same files.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    pub files: Vec<Changed>,
}

/// One file of [`Changes`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changed {
    /// From the top of the repository.
    pub path: String,
    /// Lines added and removed, unless Git sees it as binary.
    pub lines: Option<(usize, usize)>,
    /// Whether it was there when the run started, and is there now.
    pub was: bool,
    pub is: bool,
    /// What Git names its contents now, so that a change since is seen.
    pub now: String,
    /// Whether someone else, the user or another run, also changed it while
    /// the run went on, so not all of it is the run's.
    #[serde(default)]
    pub others: bool,
    /// As Git writes a diff of it, unless it is binary or over [`MOST`].
    pub patch: Option<String>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// How many lines all of it adds and removes.
    pub fn lines(&self) -> (usize, usize) {
        let counted = self.files.iter().filter_map(|file| file.lines);
        counted.fold((0, 0), |(added, removed), (more, fewer)| {
            (added + more, removed + fewer)
        })
    }
}

/// [`Changes`] from what `diff-tree --raw --numstat -z` and `-p` print.
pub fn read(listed: &[u8], patch: &str) -> Option<Changes> {
    let mut fields = listed.split(|byte| *byte == 0).map(String::from_utf8_lossy);
    let mut files: Vec<Changed> = Vec::new();
    let mut counted = 0;
    while let Some(field) = fields.next().filter(|field| !field.is_empty()) {
        if let Some(how) = field.strip_prefix(':') {
            // :old mode, new mode, old object, new object, what became of it
            let how: Vec<&str> = how.split(' ').collect();
            let [_, _, _, now, became] = how[..] else {
                return None;
            };
            files.push(Changed {
                path: fields.next()?.into_owned(),
                lines: None,
                was: became != "A",
                is: became != "D",
                now: match became {
                    "D" => String::new(),
                    _ => now.to_owned(),
                },
                others: false,
                patch: None,
            });
        } else {
            let mut parts = field.splitn(3, '\t');
            let (added, removed, path) = (parts.next()?, parts.next()?, parts.next()?);
            let file = files.get_mut(counted).filter(|file| file.path == path)?;
            file.lines = added.parse().ok().zip(removed.parse().ok());
            counted += 1;
        }
    }
    let starts = patch
        .match_indices("diff --git ")
        .map(|(at, _)| at)
        .filter(|at| *at == 0 || patch.as_bytes()[at - 1] == b'\n');
    let mut starts: Vec<usize> = starts.collect();
    if starts.len() != files.len() || counted != files.len() {
        return None;
    }
    starts.push(patch.len());
    for (file, bounds) in files.iter_mut().zip(starts.windows(2)) {
        let shown = &patch[bounds[0]..bounds[1]];
        if file.lines.is_some() && shown.len() <= MOST {
            file.patch = Some(shown.to_owned());
        }
    }
    Some(Changes { files })
}

/// One part of a file's patch: lines that changed together, with those
/// around them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    /// Where it is, counted from 1, before and after the change. A side that
    /// has no lines names the line it comes after.
    pub old_start: usize,
    pub new_start: usize,
    /// The first line that changed: whether it is on the new side, and where.
    pub first: (bool, usize),
    /// The text it had before and has now, ends of lines included.
    old: String,
    new: String,
}

/// The parts of `patch`, a diff of one file as Git writes it.
pub fn parts(patch: &str) -> Vec<Part> {
    let mut parts: Vec<Part> = Vec::new();
    // Which side the last line was on, for Git's note that it has no end.
    let (mut last, mut old_at, mut new_at) = (' ', 0, 0);
    for line in patch.split('\n') {
        if let Some(header) = line.strip_prefix("@@ -") {
            let Some((old_start, new_start)) = header_starts(header) else {
                continue;
            };
            parts.push(Part {
                old_start,
                new_start,
                first: (true, 0),
                old: String::new(),
                new: String::new(),
            });
            (old_at, new_at) = (old_start.max(1), new_start.max(1));
            continue;
        }
        let Some(part) = parts.last_mut() else {
            continue;
        };
        let mut letters = line.chars();
        let sign = letters.next();
        let text = letters.as_str();
        let end = |side: &mut String| {
            side.push_str(text);
            side.push('\n');
        };
        match sign {
            Some(' ') => {
                end(&mut part.old);
                end(&mut part.new);
                (old_at, new_at) = (old_at + 1, new_at + 1);
            }
            Some('-') => {
                if part.first.1 == 0 {
                    part.first = (false, old_at);
                }
                end(&mut part.old);
                old_at += 1;
            }
            Some('+') => {
                if part.first.1 == 0 {
                    part.first = (true, new_at);
                }
                end(&mut part.new);
                new_at += 1;
            }
            // "\ No newline at end of file", about the line before.
            Some('\\') => {
                if last != '+' {
                    part.old.pop();
                }
                if last != '-' {
                    part.new.pop();
                }
            }
            _ => continue,
        }
        last = sign.unwrap_or(' ');
    }
    parts
}

/// The starts of `-a,b +c,d @@`.
fn header_starts(header: &str) -> Option<(usize, usize)> {
    let (old, rest) = header.split_once(" +")?;
    let new = rest.split(' ').next()?;
    let start = |range: &str| range.split(',').next()?.parse().ok();
    Some((start(old)?, start(new)?))
}

/// `now`, the text of a file whose diff is `patch`, with the part numbered
/// `part` as it was before. Fails if that part is not as the diff has it.
pub fn without_part(now: &str, patch: &str, part: usize) -> Result<String, &'static str> {
    const CHANGED: &str = "This part of the file has changed since. Look at the changes again.";
    let part = parts(patch).into_iter().nth(part).ok_or(CHANGED)?;
    // A side with no lines names the line it comes after.
    let line = match part.new.is_empty() {
        true => part.new_start,
        false => part.new_start.saturating_sub(1),
    };
    let mut at = 0;
    for _ in 0..line {
        at += now[at..].find('\n').ok_or(CHANGED)? + 1;
    }
    if !now[at..].starts_with(&part.new) {
        return Err(CHANGED);
    }
    let rest = &now[at + part.new.len()..];
    Ok(format!("{}{}{rest}", &now[..at], part.old))
}

/// `path` if it names a file in a folder, from its top, and nothing else.
pub fn checked(path: &str) -> Result<&str> {
    let plain = Path::new(path)
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    ensure!(
        plain && !path.is_empty(),
        "{} is not a file of the run's.",
        visible(path)
    );
    Ok(path)
}

/// Where the file `path` is under `root`, if its folder is in `root` as the
/// system finds it, links and all.
pub fn inside(root: &Path, path: &str) -> Result<PathBuf> {
    let at = root.join(checked(path)?);
    let folder = at.parent().and_then(real).zip(real(root));
    ensure!(
        folder.is_some_and(|(folder, root)| folder.starts_with(root)),
        "{} is not in the folder any more.",
        visible(path)
    );
    Ok(at)
}

/// Put the part numbered `part` of `file` under `root` back as it was.
pub fn take_back_part(root: &Path, file: &Changed, part: usize) -> Result<()> {
    let patch = file.patch.as_deref();
    let patch = patch.context("Only all of this file can be taken back.")?;
    let at = inside(root, &file.path)?;
    let is = at.symlink_metadata()?;
    ensure!(is.is_file(), "{} is not a plain file.", visible(&file.path));
    let text = std::fs::read_to_string(&at)
        .with_context(|| format!("{} is not text", visible(&file.path)))?;
    let back = without_part(&text, patch, part).map_err(|why| anyhow!(why))?;
    std::fs::write(&at, back)?;
    Ok(())
}

/// Delete the file `path` under `root`, which was not there when the run
/// started.
pub fn remove(root: &Path, path: &str) -> Result<()> {
    let at = inside(root, path)?;
    let is = at.symlink_metadata();
    ensure!(
        !is.as_ref().is_ok_and(|is| is.is_dir()),
        "{} is a folder now.",
        visible(path)
    );
    if is.is_ok() {
        std::fs::remove_file(&at)?;
    }
    Ok(())
}

/// Whether `file` is as `seen` says, but for whose its changes are.
pub fn unchanged(file: Option<&Changed>, seen: &Changed) -> bool {
    file.is_some_and(|file| {
        let file = Changed {
            others: seen.others,
            ..file.clone()
        };
        file == *seen
    })
}

/// What the user says about some lines of a file's diff, for the agent.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Comment {
    pub path: String,
    pub lines: Lines,
    /// The lines, as the diff shows them.
    pub quoted: String,
    pub text: String,
}

/// The lines from one to another, in the order the diff shows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Lines {
    pub from: Side,
    pub to: Side,
}

/// Where a line is, counted from 1: in the file as it was before, or as it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Was(usize),
    Is(usize),
}

impl Lines {
    /// Which they are, as the user and the agent count them.
    pub fn told(&self) -> String {
        let (from, to, before) = match (self.from, self.to) {
            (Side::Is(from), Side::Is(to)) => (from, to, false),
            (Side::Was(from), Side::Was(to)) => (from, to, true),
            (_, Side::Is(to) | Side::Was(to)) => return format!("around line {to}"),
        };
        match (from == to, before) {
            (true, false) => format!("line {from}"),
            (true, true) => format!("line {from} as it was before"),
            (false, _) => {
                let before = if before { " as they were before" } else { "" };
                format!("lines {}–{}{before}", from.min(to), from.max(to))
            }
        }
    }
}

/// A message with `comments`, each saying exactly where it belongs, and then
/// what the user `typed`.
pub fn commented(comments: &[Comment], typed: &str) -> String {
    if comments.is_empty() {
        return typed.to_owned();
    }
    let mut message = String::from("Comments on the changes:\n");
    for (number, comment) in comments.iter().enumerate() {
        let fence = fence(&comment.quoted);
        message.push_str(&format!(
            "\n{}. `{}`, {}:\n{fence}\n{}\n{fence}\n{}\n",
            number + 1,
            comment.path,
            comment.lines.told(),
            comment.quoted,
            comment.text,
        ));
    }
    if !typed.trim().is_empty() {
        message.push_str(&format!("\n{}", typed.trim()));
    }
    message
}

/// A fence for code that holds `text`: longer than any run of backticks in it.
fn fence(text: &str) -> String {
    let longest = text
        .split(|letter| letter != '`')
        .map(str::len)
        .max()
        .unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "diff --git a/f.txt b/f.txt\nindex de98044..a7bc997 100644\n--- a/f.txt\n\
                         +++ b/f.txt\n@@ -1,3 +1,4 @@\n a\n-b\n+B\n c\n+d\n@@ -9,4 +10,3 @@ fn x\n \
                         i\n-j\n k\n l\n";

    #[test]
    fn a_diff_is_read_file_by_file() {
        let listed = b":100644 100644 aaa bbb M\0f.txt\0:000000 100644 000 ccc A\0g.txt\0\
                       :100644 000000 ddd 000 D\0p.png\0\
                       2\t1\tf.txt\x001\t0\tg.txt\x00-\t-\tp.png\x00";
        let patch = "diff --git a/f.txt b/f.txt\n@@ -1 +1,2 @@\n-a\n+b\n+c\n\
                     diff --git a/g.txt b/g.txt\nnew file mode 100644\n@@ -0,0 +1 @@\n+diff --git x\n\
                     diff --git a/p.png b/p.png\nBinary files a/p.png and /dev/null differ\n";
        let changes = read(listed, patch).unwrap();
        let [f, g, p] = &changes.files[..] else {
            panic!("{changes:?}");
        };
        assert_eq!(
            (f.lines, f.was, f.is, &*f.now),
            (Some((2, 1)), true, true, "bbb")
        );
        assert!(f.patch.as_ref().unwrap().ends_with("+c\n"));
        assert_eq!((g.was, g.is), (false, true));
        assert!(g.patch.as_ref().unwrap().ends_with("+diff --git x\n"));
        assert_eq!((p.lines, p.is, &*p.now, &p.patch), (None, false, "", &None));
        assert_eq!(changes.lines(), (3, 1));
        assert!(read(b":100644 100644 a b M\0f.txt\0", "").is_none());
    }

    #[test]
    fn only_a_plain_path_is_a_file_of_the_runs() {
        assert!(checked("src/a.rs").is_ok());
        for path in ["", "/etc/passwd", "../x", "src/../../x", "./a"] {
            assert!(checked(path).is_err(), "{path}");
        }
    }

    #[test]
    fn a_patch_is_read_part_by_part() {
        let parts = parts(PATCH);
        assert_eq!(parts.len(), 2);
        assert_eq!((parts[0].old_start, parts[0].new_start), (1, 1));
        assert_eq!(parts[0].first, (false, 2));
        assert_eq!(
            (parts[0].old.as_str(), parts[0].new.as_str()),
            ("a\nb\nc\n", "a\nB\nc\nd\n")
        );
        assert_eq!(parts[1].first, (false, 10));
    }

    #[test]
    fn one_part_goes_back_and_the_rest_stays() {
        let mut now: Vec<String> = (1..=13).map(|n| format!("{n}\n")).collect();
        now.splice(
            0..2,
            ["a\n".into(), "B\n".into(), "c\n".into(), "d\n".into()],
        );
        now.splice(9..12, ["i\n".into(), "k\n".into(), "l\n".into()]);
        let now = now.concat();
        let back = without_part(&now, PATCH, 0).unwrap();
        assert!(back.starts_with("a\nb\nc\n3\n"), "{back}");
        assert!(back.contains("i\nk\nl\n"), "{back}");
        let back = without_part(&now, PATCH, 1).unwrap();
        assert!(back.starts_with("a\nB\nc\nd\n"), "{back}");
        assert!(back.contains("i\nj\nk\nl\n"), "{back}");
        // Not as the diff has it.
        let other = now.replace("B\n", "BB\n");
        assert!(without_part(&other, PATCH, 0).is_err());
        assert!(without_part(&now, PATCH, 2).is_err());
    }

    #[test]
    fn ends_of_lines_and_files_are_kept_as_they_were() {
        let patch = "@@ -1,2 +1,2 @@\n a\r\n-b\n\\ No newline at end of file\n+c\n";
        let back = without_part("a\r\nc\n", patch, 0).unwrap();
        assert_eq!(back, "a\r\nb");
        // Lines added to an empty file, and all of a file's lines removed.
        assert_eq!(
            without_part("x\ny\n", "@@ -0,0 +1,2 @@\n+x\n+y\n", 0).unwrap(),
            ""
        );
        assert_eq!(without_part("", "@@ -1 +0,0 @@\n-x\n", 0).unwrap(), "x\n");
        // Lines added after the second.
        let patch = "@@ -2,0 +3,1 @@\n+new\n";
        assert_eq!(
            without_part("1\n2\nnew\n3\n", patch, 0).unwrap(),
            "1\n2\n3\n"
        );
    }

    #[test]
    fn a_comment_says_which_lines_it_is_about() {
        let told = |from, to| Lines { from, to }.told();
        assert_eq!(told(Side::Is(12), Side::Is(12)), "line 12");
        assert_eq!(told(Side::Is(14), Side::Is(12)), "lines 12–14");
        assert_eq!(
            told(Side::Was(3), Side::Was(4)),
            "lines 3–4 as they were before"
        );
        assert_eq!(told(Side::Was(3), Side::Is(5)), "around line 5");
        assert_eq!(fence("let a = `b`;"), "```");
        assert_eq!(fence("````"), "`````");
    }

    #[test]
    fn comments_go_as_one_message_that_says_where_each_belongs() {
        let comment = |from, to, quoted: &str, text: &str| Comment {
            path: "src/a.rs".into(),
            lines: Lines { from, to },
            quoted: quoted.into(),
            text: text.into(),
        };
        let quoted = " 2 if is_leap(year) => 29,\n 2 => 28,";
        let comments = [
            comment(Side::Is(8), Side::Is(9), quoted, "Keep it short."),
            comment(Side::Was(3), Side::Was(3), "-Dates.", "Why did this go?"),
        ];
        let sent = commented(&comments, "  And run the tests. ");
        assert_eq!(
            sent,
            "Comments on the changes:\n\n\
             1. `src/a.rs`, lines 8–9:\n```\n 2 if is_leap(year) => 29,\n 2 => 28,\n```\nKeep it short.\n\n\
             2. `src/a.rs`, line 3 as it was before:\n```\n-Dates.\n```\nWhy did this go?\n\n\
             And run the tests."
        );
        assert_eq!(commented(&[], "Just this."), "Just this.");
    }
}
