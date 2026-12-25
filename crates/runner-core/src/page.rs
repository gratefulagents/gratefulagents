//! A page the agent made, such as a mockup of a screen, and opens for the
//! user.
//!
//! The run keeps it as it was when it was shown, so it can be looked at
//! wherever the run is, also once its file has changed or is gone. An agent
//! wrote it, maybe after what it read on the web, so wherever it is shown it is
//! cut off: its own scripts run, but load nothing, and reach no file and
//! nothing of ours.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rig_core::completion::ToolDefinition;
use serde_json::json;

use crate::picture;
use crate::tools::visible;

pub const TOOL: &str = "show_page";
/// The most bytes of one, as each time it is shown the run's events hold it.
const MAX_BYTES: u64 = 1 << 20;
/// How many of the things that do not load the model is told of, and how many
/// letters of each.
const NAMED: usize = 5;
const LETTERS: usize = 100;

/// What a page may load wherever it is shown, as a Content-Security-Policy:
/// what it holds itself, and nothing from anywhere else.
///
/// Browsers still reach out for it in ways that no policy is asked about, such
/// as `preconnect` and WebRTC. So it takes more than this where a page opens
/// by itself.
pub const POLICY: &str = "default-src 'none'; script-src 'unsafe-inline' 'unsafe-eval'; \
    style-src 'unsafe-inline'; img-src data: blob:; media-src data: blob:; font-src data:; \
    form-action 'none'; base-uri 'none'";

pub fn definition() -> ToolDefinition {
    ToolDefinition::new(
        TOOL.try_into().expect("a valid name"),
        "Open an HTML page for the user, beside the conversation: a mockup or prototype of a \
         screen they ask for, or whatever else is clearer to see than to read. First write it as \
         one file with apply_patch, in /tmp unless they want it in the project. When you change \
         it, call this again, which replaces what they see. Keep its styles, scripts and images \
         in the file: scripts run, but nothing loads from the web or from other files, links \
         lead only to places in the page, and nothing is stored.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "The HTML file. Absolute, or relative to the workspace."},
                "title": {
                    "type": "string",
                    "description": "What it shows in a few words, which the user sees, such as \"Sign-in screen\".",
                },
            },
            "required": ["path", "title"],
        }),
    )
}

/// `page` with [`POLICY`] before all else in it, for where nothing but the
/// page can say it. Whatever it starts with, it is never in quirks mode then,
/// and what it says of its own `<html>` and `<body>` still counts.
pub fn cut_off(page: &str) -> String {
    format!(
        "<!doctype html><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{POLICY}\">{page}"
    )
}

/// The page in the file at `path`.
pub(crate) async fn read(path: &Path) -> Result<String> {
    let page = String::from_utf8(picture::read_up_to(path, MAX_BYTES).await?);
    // Not every place that keeps or shows it takes a zero byte.
    let page = page.ok().filter(|page| !page.contains('\0'));
    let page = page.context("it is not text in UTF-8")?;
    let page = page.trim_start_matches('\u{feff}').trim();
    ensure!(
        page.starts_with('<'),
        "it is not HTML, which starts with a tag"
    );
    Ok(page.to_owned())
}

/// What the model is told of a `page` that the user can see.
pub(crate) fn told(page: &str) -> String {
    let mut told = "The user can see it now in gratefulagents.".to_owned();
    let missing = missing(page);
    if !missing.is_empty() {
        let named = missing.iter().take(NAMED).map(|one| visible(one));
        let mut named: Vec<String> = named
            .map(|one| one.chars().take(LETTERS).collect())
            .collect();
        if let more @ 1.. = missing.len().saturating_sub(NAMED) {
            named.push(format!("{more} more"));
        }
        told.push_str(&format!(
            " But these do not load, as they are not in the page: {}. Put what it needs of them \
             into it, and show it again.",
            named.join(", ")
        ));
    }
    told
}

/// What `page` wants to load that it does not hold, as far as its text tells:
/// what its tags, its styles and its scripts name.
fn missing(page: &str) -> Vec<&str> {
    let mut missing = Vec::new();
    for mark in [
        "src=", "href=", "url(", "@import ", " from ", "import(", "fetch(",
    ] {
        for (at, _) in page.match_indices(mark) {
            let before = &page[..at];
            let rest = page[at + mark.len()..].trim_start();
            let (value, quoted) = match rest.chars().next() {
                Some(quote @ ('"' | '\'')) => (rest[1..].split(quote).next(), true),
                _ => (rest.split([' ', '\n', ')', '>']).next(), false),
            };
            let value = value.unwrap_or_default();
            // The tag it is in, if that is not over.
            let tag = before.rsplit_once('<').map_or("", |(_, tag)| tag);
            let tag = tag.split_whitespace().next().filter(|_| !tag.contains('>'));
            let loads = match mark {
                "src=" => tag.is_some() && before.ends_with(char::is_whitespace),
                // Not where a click would lead.
                "href=" => matches!(tag, Some("link" | "image" | "use")),
                "url(" => !before.ends_with("new "),
                // It is also a plain word.
                " from " => quoted && ["http", ".", "/"].iter().any(|it| value.starts_with(it)),
                _ => quoted,
            };
            // A place in the page, or something it holds or puts together.
            let own = value.is_empty()
                || ["#", "data:", "blob:", "about:"]
                    .iter()
                    .any(|own| value.starts_with(own))
                || value.contains(|c: char| c.is_whitespace() || "{}$<>'\"".contains(c));
            if loads && !own && !missing.contains(&value) {
                missing.push(value);
            }
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_says_what_it_does_not_hold() {
        let whole = r##"<!doctype html><html lang="en"><head><title>Sign in</title>
            <link rel="icon" href="data:image/svg+xml,<svg/>">
            <style>body { background: url("data:image/png;base64,AA") } .a { fill: url(#shade) }</style>
            </head><body><a href="https://example.test/help">Help</a> <a href="#top">Up</a>
            <img src="data:image/png;base64,AA" alt="a letter from "home"">
            <svg><use href="#key"/></svg>
            <script>
            const link = new URL("https://example.test/a");
            box.innerHTML = `<img src="${photo}">` + '<img src="' + photo + '">';
            </script></body></html>"##;
        assert_eq!(missing(whole), Vec::<&str>::new());
        assert_eq!(told(whole), "The user can see it now in gratefulagents.");

        let linked = r#"<link rel="stylesheet" href="https://fonts.example.test/css2?family=Inter+Tight:wght@400;700">
            <script src="https://cdn.example.test/tailwind.js"></script>
            <script src='app.js'></script><script src='app.js'></script>
            <style>@import "more.css"; .a { background: url(img/photo.jpg) }</style>
            <script type="module">import { h } from "https://esm.example.test/h";
            fetch('/api/me').then(show); import("./late.js");</script>"#;
        let mut found = missing(linked);
        found.sort_unstable();
        assert_eq!(
            found,
            [
                "./late.js",
                "/api/me",
                "app.js",
                "https://cdn.example.test/tailwind.js",
                "https://esm.example.test/h",
                "https://fonts.example.test/css2?family=Inter+Tight:wght@400;700",
                "img/photo.jpg",
                "more.css",
            ]
        );
        let told = told(linked);
        assert!(told.contains("tailwind.js, app.js, "), "{told}");
        assert!(told.contains(", 3 more. Put"), "{told}");
    }

    #[test]
    fn a_page_is_cut_off_before_anything_in_it() {
        let page = cut_off("<!doctype html><html lang=\"en\"><script>go()</script>");
        let policy = page.find(POLICY).unwrap();
        assert!(page.starts_with("<!doctype html>") && policy < page.find("<script>").unwrap());
        assert!(!POLICY.contains('"'), "it would end where it is quoted");
        assert!(POLICY.starts_with("default-src 'none'; "));
        for elsewhere in ["*", "http", "'self'", "file", "ws"] {
            assert!(!POLICY.contains(elsewhere), "{elsewhere}");
        }
    }

    #[tokio::test]
    async fn only_a_file_of_html_is_a_page() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let whole = file("a.html", "\u{feff}\n<p>Grüße</p>\n".as_bytes());
        assert_eq!(read(&whole).await.unwrap(), "<p>Grüße</p>");
        let large = [b"<p>".as_slice(), &vec![b'x'; MAX_BYTES as usize]].concat();
        for (path, why) in [
            (dir.path().to_owned(), "not a file"),
            (file("b.png", b"\x89PNG\xff"), "not text"),
            (file("c.html", b"<p>\0</p>"), "not text"),
            (file("d.md", b"# Notes"), "not HTML"),
            (file("e.html", b" \n"), "not HTML"),
            (file("f.html", &large), "larger than 1 MB"),
        ] {
            let error = read(&path).await.unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }
}
