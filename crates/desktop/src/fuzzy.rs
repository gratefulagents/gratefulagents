//! Finding names by typing only some of their letters, in order.

use std::cmp::Reverse;
use std::ops::Range;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

/// A text that was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Which of the texts it is.
    pub at: usize,
    /// How well it fits. Only for comparing.
    pub score: u32,
    /// The bytes of the letters that were typed.
    pub letters: Vec<Range<usize>>,
}

/// The `most` texts that fit `query` best, the best first and equals as they
/// come. Everything fits an empty query.
pub fn search<'a>(query: &str, texts: impl IntoIterator<Item = &'a str>, most: usize) -> Vec<Hit> {
    // The start of a name counts for more, also after its owner's.
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let (case, marks) = (CaseMatching::Ignore, Normalization::Smart);
    let pattern = Pattern::new(query, case, marks, AtomKind::Fuzzy);
    let mut buffer = Vec::new();
    let mut found: Vec<(u32, usize, &str)> = texts
        .into_iter()
        .enumerate()
        .filter_map(|(at, text)| {
            let score = pattern.score(Utf32Str::new(text, &mut buffer), &mut matcher)?;
            Some((score, at, text))
        })
        .collect();
    found.sort_by_key(|(score, ..)| Reverse(*score));
    found.truncate(most);
    let found = found.into_iter().map(|(score, at, text)| {
        let mut typed = Vec::new();
        pattern.indices(Utf32Str::new(text, &mut buffer), &mut matcher, &mut typed);
        Hit {
            at,
            score,
            letters: letters(text, typed),
        }
    });
    found.collect()
}

/// The bytes of the letters of `text` at the places `typed`, side by side as
/// one.
fn letters(text: &str, mut typed: Vec<u32>) -> Vec<Range<usize>> {
    typed.sort_unstable();
    typed.dedup();
    // The matcher counts what a reader sees as letters, as ASCII does.
    if !text.is_ascii() {
        return Vec::new();
    }
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for at in typed.into_iter().map(|at| at as usize) {
        match ranges.last_mut() {
            Some(last) if last.end == at => last.end += 1,
            _ => ranges.push(at..at + 1),
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found<'a>(query: &str, texts: &[&'a str]) -> Vec<&'a str> {
        let hits = search(query, texts.iter().copied(), 10);
        hits.into_iter().map(|hit| texts[hit.at]).collect()
    }

    #[test]
    fn a_name_is_found_by_some_of_its_letters() {
        let names = [
            "acme/billing-service",
            "acme/website",
            "octocat/web",
            "acme/gratefulagents",
        ];
        assert_eq!(found("gragts", &names), ["acme/gratefulagents"]);
        assert_eq!(found("GRATEFULAGENTS", &names), ["acme/gratefulagents"]);
        assert_eq!(found("billsvc", &names), ["acme/billing-service"]);
        assert_eq!(found("acme web", &names), ["acme/website"]);
        assert_eq!(found("web acme", &names), ["acme/website"]);
        assert_eq!(found("zz", &names), Vec::<&str>::new());
        // As they come, with nothing typed or nothing between them.
        assert_eq!(found(" ", &names), names);
        assert_eq!(found("web", &names), ["acme/website", "octocat/web"]);
        assert_eq!(search("", names, 2).len(), 2);
    }

    #[test]
    fn the_start_of_a_word_counts_for_more() {
        let names = ["acme/cobweb-tools", "acme/new-web"];
        assert_eq!(found("web", &names)[0], "acme/new-web");
    }

    #[test]
    fn the_letters_typed_are_told() {
        let hits = search("gagents", ["gratefulagents"], 1);
        assert_eq!(hits[0].letters, [0..1, 8..14]);
        // Not where letters are longer than a byte, but it is still found.
        let hits = search("cafe", ["café-menu"], 1);
        assert_eq!(hits[0].letters, Vec::<Range<usize>>::new());
    }
}
