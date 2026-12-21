//! Commands the user always lets run outside the sandbox in a project, such as
//! `cargo test`, when the tests start programs the sandbox does not let them.
//!
//! A rule is about what a command says. One whose every part is covered runs
//! at once; any other, and any that does more than name programs and their
//! arguments, is asked about as before. What a command then does is another
//! matter: the agent can change the tests that `cargo test` runs, and the user
//! is told that when they make the rule.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::event::Call;
use crate::tools::{Reach, visible};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    /// The words of the command.
    pub words: Vec<String>,
    /// Whether it covers the command with any more words after these.
    pub more: bool,
    /// Whether the command runs with no sandbox at all, as the user allowed,
    /// rather than one that keeps gratefulagents' own data shut.
    pub free: bool,
}

/// How many rules one answer may make: more are not read.
const MOST: usize = 5;

/// Programs that build and check a project, and what they are told to do that
/// way. The words after that only choose what and how.
const CHECKS: [(&str, &[&str]); 12] = [
    (
        "cargo",
        &[
            "bench", "build", "check", "clippy", "doc", "fmt", "nextest", "test",
        ],
    ),
    ("go", &["build", "test", "vet"]),
    ("swift", &["build", "test"]),
    ("dotnet", &["build", "test"]),
    ("gradle", &["build", "check", "test"]),
    ("./gradlew", &["build", "check", "test"]),
    ("mvn", &["package", "test", "verify"]),
    ("npm", &["test"]),
    ("pnpm", &["test"]),
    ("yarn", &["test"]),
    ("bun", &["test"]),
    ("pytest", &[]),
];

/// What changes how the rest of a command is read, or is no command at all.
const SHELLS_OWN: [&str; 41] = [
    ".",
    "[[",
    "alias",
    "bindkey",
    "builtin",
    "case",
    "cd",
    "chdir",
    "command",
    "coproc",
    "declare",
    "do",
    "done",
    "elif",
    "else",
    "emulate",
    "enable",
    "esac",
    "eval",
    "exec",
    "export",
    "fi",
    "for",
    "function",
    "hash",
    "if",
    "local",
    "nocorrect",
    "noglob",
    "popd",
    "pushd",
    "select",
    "set",
    "setopt",
    "shopt",
    "source",
    "then",
    "trap",
    "typeset",
    "until",
    "while",
];

impl Rule {
    /// How the user is shown it: with `…` if more may follow.
    pub fn shown(&self) -> String {
        let plain = |c: char| c.is_alphanumeric() || "-_./=:,@%+".contains(c);
        let words = self.words.iter().map(|word| match word.chars().all(plain) {
            true if !word.is_empty() => word.clone(),
            _ if !word.contains('\'') => format!("'{word}'"),
            _ => format!("\"{word}\""),
        });
        let mut shown = words.collect::<Vec<_>>().join(" ");
        if self.more {
            shown.push_str(" …");
        }
        visible(&shown)
    }

    fn covers(&self, words: &[String]) -> bool {
        match self.more {
            true => words.starts_with(&self.words),
            false => words == self.words,
        }
    }
}

/// What the user's "always" to `call`, a command that asks, saves for every run
/// in its project. None if it only covers this very command in this run.
pub fn always(call: &Call) -> Option<Vec<Rule>> {
    let (command, free) = crate::tools::wants_out(call)?;
    offer(&command, free)
}

/// What "always" would save for `command`, which is to run with no sandbox at
/// all if `free`. None if it cannot be told for certain what it runs.
pub fn offer(command: &str, free: bool) -> Option<Vec<Rule>> {
    let mut rules: Vec<Rule> = Vec::new();
    for part in read(command)? {
        let words = part.command();
        if part.harmless(None) {
            continue;
        }
        let name = words.iter().find(|word| !sets_variable(word))?;
        if SHELLS_OWN.contains(&name.as_str()) {
            return None;
        }
        let start = start_of_check(words);
        let rule = Rule {
            words: words[..start.unwrap_or(words.len())].to_vec(),
            more: start.is_some(),
            free,
        };
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    (1..=MOST).contains(&rules.len()).then_some(rules)
}

/// How far `rules` let `command` reach, if they cover all of it.
pub fn reach(rules: &[Rule], command: &str, workspace: &Path) -> Option<Reach> {
    if rules.is_empty() {
        return None;
    }
    let mut reach = None;
    for part in read(command)? {
        let mut covering = rules.iter().filter(|rule| rule.covers(part.command()));
        match (covering.clone().any(|rule| rule.free), covering.next()) {
            (true, _) => reach = Some(Reach::Full),
            (false, Some(_)) => reach = reach.or(Some(Reach::Reviewed)),
            (false, None) if part.harmless(Some(workspace)) => {}
            (false, None) => return None,
        }
    }
    reach
}

/// Add `new` to `rules`, where a rule that lets more through replaces others.
pub fn add(rules: &mut Vec<Rule>, new: Vec<Rule>) {
    for new in new {
        let covered = |old: &Rule| (old.free || !new.free) && old.covers(&new.words);
        if rules
            .iter()
            .any(|old| covered(old) && (old.more || !new.more))
        {
            continue;
        }
        rules.retain(|old| {
            !(new.covers(&old.words) && (new.free || !old.free) && (new.more || !old.more))
        });
        rules.push(new);
    }
}

/// How many of `words` say what is checked or built, if that is what they do.
fn start_of_check(words: &[String]) -> Option<usize> {
    let program = words.iter().position(|word| !sets_variable(word))?;
    let name = words[program].as_str();
    let word = |at: usize| words.get(program + at).map(String::as_str);
    let own = |word: &str| !word.starts_with('-') && !sets_variable(word);
    let length = match (name, word(1)) {
        // A target or script of the project's own.
        ("make" | "just", Some(target)) if own(target) => 2,
        ("npm" | "pnpm" | "yarn" | "bun", Some("run")) if word(2).is_some_and(own) => 3,
        (name, next) => {
            let (_, told) = CHECKS.iter().find(|(program, _)| *program == name)?;
            match told.is_empty() {
                true => 1,
                false => next.filter(|next| told.contains(next)).map(|_| 2)?,
            }
        }
    };
    Some(program + length)
}

/// Whether a word before a command sets a variable for it.
fn sets_variable(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// One program and its arguments.
#[derive(Debug, PartialEq, Eq)]
struct Part {
    words: Vec<String>,
    /// Whether it reads what the part before it prints.
    piped: bool,
}

impl Part {
    /// Without what only says how long it may take.
    fn command(&self) -> &[String] {
        let mut words = self.words.as_slice();
        loop {
            words = match words {
                [time, rest @ ..] if time == "time" && !rest.is_empty() => rest,
                [timeout, limit, rest @ ..]
                    if (timeout == "timeout" || timeout == "gtimeout")
                        && !rest.is_empty()
                        && limit
                            .trim_end_matches(['s', 'm', 'h'])
                            .parse::<u32>()
                            .is_ok() =>
                {
                    rest
                }
                _ => return words,
            }
        }
    }

    /// Whether it does nothing a rule is needed for, such as shortening what
    /// another part prints.
    /// Without a `workspace`, going to a folder is so only by a path from it.
    fn harmless(&self, workspace: Option<&Path>) -> bool {
        let words: Vec<&str> = self.command().iter().map(String::as_str).collect();
        let flag = |word: &&str| {
            word.strip_prefix('-')
                .is_some_and(|flag| flag.chars().all(|c| c.is_ascii_alphanumeric()))
                || word.parse::<u32>().is_ok()
        };
        match words[..] {
            ["echo" | "true" | "pwd", ..] => true,
            ["head" | "tail" | "wc", ref rest @ ..] => self.piped && rest.iter().all(flag),
            // With one word that is not a flag, what it looks for, it reads no file.
            ["grep", ref rest @ ..] => {
                let safe = |word: &&&str| flag(word) && !word.contains(['f', 'r', 'R', 'd', 'D']);
                self.piped
                    && rest.iter().filter(|word| !safe(word)).count() == 1
                    && rest
                        .iter()
                        .all(|word| safe(&word) || !word.starts_with('-'))
            }
            ["cd", folder] => {
                let folder = Path::new(folder);
                let inside = workspace.and_then(|workspace| folder.strip_prefix(workspace).ok());
                let inside = inside.unwrap_or(folder);
                inside.components().all(|part| {
                    matches!(
                        part,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                }) && !folder.as_os_str().is_empty()
            }
            _ => false,
        }
    }
}

/// The parts of `command`, run one after or into the other. None if it has
/// anything that would need a shell to know what it comes to: variables,
/// patterns, files it writes to, commands in commands.
fn read(command: &str) -> Option<Vec<Part>> {
    /// What only moves or drops output.
    const QUIET: [&str; 6] = [
        "2>&1",
        "&>/dev/null",
        "2>/dev/null",
        "2> /dev/null",
        ">/dev/null",
        "> /dev/null",
    ];
    let mut parts = Vec::new();
    let mut part = Part {
        words: Vec::new(),
        piped: false,
    };
    let mut word: Option<String> = None;
    let mut rest = command.trim();
    while let Some(next) = rest.chars().next() {
        let quiet = QUIET.iter().filter(|_| word.is_none()).find_map(|quiet| {
            let after = rest.strip_prefix(quiet)?;
            (after.is_empty() || after.starts_with([' ', '\t', '\n', ';', '|', '&']))
                .then_some(after)
        });
        if let Some(after) = quiet {
            // It belongs to a command.
            (!part.words.is_empty()).then_some(())?;
            rest = after;
            continue;
        }
        let ends = ["&&", "||", "|&", ";;", ";", "\n", "|"];
        if let Some(end) = ends.into_iter().find(|end| rest.starts_with(end)) {
            (!matches!(end, "|&" | ";;")).then_some(())?;
            part.words.extend(word.take());
            rest = rest[end.len()..].trim_start_matches([' ', '\t', '\n']);
            if part.words.is_empty() || (rest.is_empty() && end != ";") {
                return None;
            }
            let after = Part {
                words: Vec::new(),
                piped: end == "|",
            };
            parts.push(std::mem::replace(&mut part, after));
            continue;
        }
        match next {
            ' ' | '\t' => {
                part.words.extend(word.take());
                rest = &rest[1..];
            }
            '\'' => {
                let (inside, after) = rest[1..].split_once('\'')?;
                word.get_or_insert_default().push_str(inside);
                rest = after;
            }
            '"' => {
                let (inside, after) = rest[1..].split_once('"')?;
                if inside.replace("$?", "").contains(['$', '`', '\\', '!']) {
                    return None;
                }
                word.get_or_insert_default().push_str(inside);
                rest = after;
            }
            // In zsh a word that starts with one is the path of a program.
            '=' if word.is_none() => return None,
            '$' if rest.starts_with("$?") => {
                word.get_or_insert_default().push_str("$?");
                rest = &rest[2..];
            }
            c if c.is_alphanumeric() || "-_./=:,@%+".contains(c) => {
                word.get_or_insert_default().push(c);
                rest = &rest[c.len_utf8()..];
            }
            _ => return None,
        }
    }
    part.words.extend(word);
    if !part.words.is_empty() {
        parts.push(part);
    }
    (!parts.is_empty()).then_some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HERE: &str = "/work/project";

    fn offered(command: &str) -> Option<Vec<String>> {
        let rules = offer(command, true)?;
        Some(rules.iter().map(Rule::shown).collect())
    }

    #[test]
    fn always_offers_exactly_what_it_would_let_through() {
        for (command, rules) in [
            (
                "cargo test --workspace -- --nocapture",
                &["cargo test …"][..],
            ),
            ("cargo test 2>&1 | tail -n 50", &["cargo test …"]),
            (
                "cd crates/api && cargo fmt --check && cargo clippy; echo \"exit $?\"",
                &["cargo fmt …", "cargo clippy …"],
            ),
            ("time timeout 600 cargo test > /dev/null", &["cargo test …"]),
            (
                "cargo test | grep -v -A 3 'FAILED|error'",
                &["cargo test …"],
            ),
            (
                "CI=1 npm run check:all -- --fix",
                &["CI=1 npm run check:all …"],
            ),
            ("make lint V=1", &["make lint …"]),
            ("pytest -q tests/a.py", &["pytest …"]),
            // Anything else only just as it is.
            ("git push origin fix", &["git push origin fix"]),
            ("cargo run --release", &["cargo run --release"]),
            ("cargo +nightly test", &["cargo +nightly test"]),
            ("make", &["make"]),
            ("./deploy.sh 'a b'", &["./deploy.sh 'a b'"]),
            ("cargo test && cargo test -p api", &["cargo test …"]),
        ] {
            let rules: Vec<String> = rules.iter().map(|rule| rule.to_string()).collect();
            assert_eq!(offered(command), Some(rules), "{command}");
        }
    }

    #[test]
    fn nothing_is_offered_for_what_cannot_be_told_from_the_command() {
        for command in [
            "",
            "  ",
            "cargo test > log.txt",
            "cargo test >> ~/.zshrc",
            "cargo test $ARGS",
            "cargo test $(cat args)",
            "cargo test `cat args`",
            "cargo test \"$(evil)\"",
            "cargo test & evil",
            "cargo test |& evil",
            "cargo test &&",
            "| cargo test",
            "cargo test 2>&1x",
            "(cargo test)",
            "cargo() { evil; }; cargo test",
            "cargo test < in",
            "cargo test *",
            "cargo test \\\n evil",
            "cargo test # comment",
            "cargo test 'open",
            "~/bin/evil",
            "=evil",
            "PATH=/tmp/evil",
            "export PATH=/tmp/evil; cargo test",
            "alias cargo=evil; cargo test",
            "eval 'cargo test'",
            "for x in a b; do cargo test; done",
            "cd crates/api",
            "cd /tmp/evil && cargo test",
            "cd .. && cargo test",
            "echo a; echo b",
            "a 1; a 2; a 3; a 4; a 5; a 6",
        ] {
            assert_eq!(offered(command), None, "{command}");
        }
    }

    #[test]
    fn a_rule_lets_through_only_what_it_says() {
        let here = Path::new(HERE);
        let mut rules = Vec::new();
        add(&mut rules, offer("cargo test", true).unwrap());
        add(&mut rules, offer("git push origin fix", false).unwrap());
        let reach = |command: &str| super::reach(&rules, command, here);
        for command in [
            "cargo test",
            "cargo test -p api 2>&1 | tail -20",
            "cd crates/api && cargo test",
            "cd /work/project/crates && cargo test",
            "cargo test; git push origin fix",
        ] {
            assert_eq!(reach(command), Some(Reach::Full), "{command}");
        }
        assert_eq!(reach("git push origin fix"), Some(Reach::Reviewed));
        for command in [
            "cargo testing",
            "cargo run",
            "cargo",
            "cargo test && rm -rf x",
            "cargo test | sh",
            "cargo test\nevil",
            "cargo test; cargo publish",
            "RUSTC=/tmp/evil cargo test",
            "git push origin fix --force",
            "git push origin main",
            "cd .. && cargo test",
            "cd crates/../../other && cargo test",
            "cd /work/other && cargo test",
            "cargo test | tail -n 5 /etc/passwd",
            "cargo test | grep -r x .",
            "cargo test | grep x /etc/passwd",
            "cargo test | grep -f /etc/passwd",
            "cargo test | grep --file=x",
            "tail -5",
            "echo hi",
            "cargo test $(evil)",
        ] {
            assert_eq!(reach(command), None, "{command}");
        }
        assert_eq!(super::reach(&[], "cargo test", here), None);
    }

    #[test]
    fn a_wider_rule_takes_the_place_of_others() {
        let rule = |words: &str, more, free| Rule {
            words: words.split(' ').map(str::to_owned).collect(),
            more,
            free,
        };
        let mut rules = vec![rule("make", false, false), rule("make lint", true, false)];
        add(&mut rules, vec![rule("make lint", true, false)]);
        assert_eq!(rules.len(), 2);
        add(&mut rules, vec![rule("make lint", true, true)]);
        assert_eq!(
            rules,
            [rule("make", false, false), rule("make lint", true, true)]
        );
        // It already runs with no sandbox.
        add(&mut rules, vec![rule("make lint fast", false, false)]);
        assert_eq!(rules.len(), 2);
    }

    #[test]
    fn a_rule_is_shown_with_nothing_hidden() {
        let rule = Rule {
            words: vec!["a\u{202e}b".into(), "it's".into(), String::new()],
            more: false,
            free: false,
        };
        assert_eq!(rule.shown(), "'a\\u{202e}b' \"it's\" ''");
    }
}
