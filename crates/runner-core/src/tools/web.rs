//! Send only the approved query, first to DuckDuckGo and, if blocked, to
//! Mwmbl. Neither a redirect nor a result can send the runner anywhere else.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, StatusCode, redirect};
use scraper::{Html, Selector};
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{Call, Reach, ToolStatus, Tools, visible};

pub(super) const TOOL: &str = "web_search";
pub(super) const MAX_QUERY: usize = 512;
const DUCKDUCKGO: &str = "https://html.duckduckgo.com/html/";
const MWMBL: &str = "https://api.mwmbl.org/search/";
const MAX_BYTES: usize = 512 * 1024;
const RESULTS: usize = 8;

/// Review and send exactly the same text.
pub(super) fn query<'a>(tools: &Tools, call: &'a Call) -> Result<&'a str> {
    let args = &call.arguments;
    let query = args["query"].as_str().unwrap_or_default().trim();
    ensure!(
        !query.is_empty() && args.as_object().is_some_and(|a| a.len() == 1),
        "Give web_search just one query."
    );
    ensure!(
        query.chars().count() <= MAX_QUERY
            && !query.contains(char::is_control)
            && visible(query) == query,
        "Use one line of at most {MAX_QUERY} visible characters."
    );
    ensure!(
        !tools
            .hidden()
            .iter()
            .any(|(_, value)| !value.is_empty() && query.contains(value)),
        "The search would send a secret."
    );
    Ok(query)
}

pub(super) async fn run(
    tools: &Tools,
    call: &Call,
    reach: Reach,
    cancel: &CancellationToken,
) -> Result<(ToolStatus, String)> {
    let query = query(tools, call)?;
    ensure!(
        reach != Reach::Sandbox,
        "This search needs permission first."
    );
    tokio::select! {
        biased;
        () = cancel.cancelled() => Ok((ToolStatus::Interrupted, "The search was stopped.".into())),
        result = search(DUCKDUCKGO, MWMBL, query) => Ok((ToolStatus::Ok, result?)),
    }
}

async fn search(duckduckgo: &str, mwmbl: &str, query: &str) -> Result<String> {
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .user_agent("gratefulagents/0.1")
        .build()?;
    let url = Url::parse_with_params(duckduckgo, [("q", query)])?;
    if let Some(bytes) = fetch(&client, "DuckDuckGo", url).await?
        && let Some(results) = html_results(&String::from_utf8_lossy(&bytes))?
    {
        return Ok(results);
    }

    let url = Url::parse_with_params(mwmbl, [("s", query)])?;
    let bytes = fetch(&client, "Mwmbl", url)
        .await
        .context("DuckDuckGo blocked the search")?
        .context("DuckDuckGo and Mwmbl both blocked the search. Try again later.")?;
    let results = mwmbl_results(&bytes).context("DuckDuckGo blocked the search")?;
    Ok(format!(
        "Results from Mwmbl (DuckDuckGo blocked the search):\n\n{results}"
    ))
}

/// Only an explicit block permits trying the second search engine.
async fn fetch(client: &Client, name: &str, url: Url) -> Result<Option<Vec<u8>>> {
    // Request errors may include the URL, and error pages may echo the query.
    let failed = |error: reqwest::Error| match error.is_timeout() {
        true => anyhow::anyhow!("{name} took too long to answer."),
        false => anyhow::anyhow!("Could not get search results from {name}."),
    };
    let mut response = client.get(url).send().await.map_err(failed)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::ACCEPTED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            return Ok(None);
        }
        status => bail!("{name} returned HTTP {}.", status.as_u16()),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_BYTES,
            "The response from {name} was too large."
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

fn html_results(html: &str) -> Result<Option<String>> {
    let page = Html::parse_document(html);
    let selector = |css| Selector::parse(css).expect("valid search selector");
    if page
        .select(&selector("#challenge-form, .anomaly-modal"))
        .next()
        .is_some()
    {
        return Ok(None);
    }
    if page.select(&selector(".no-results")).next().is_some() {
        return Ok(Some("No results found.".into()));
    }
    let title = selector("a.result__a[href]");
    let snippet = selector(".result__snippet");
    let items = selector(".result:not(.result--ad)");
    let hits = page.select(&items).filter_map(|item| {
        let link = item.select(&title).next()?;
        let url = destination(link.attr("href")?)?;
        let snippet = item
            .select(&snippet)
            .next()
            .map(|part| part.text().collect())
            .unwrap_or_default();
        Some((url, link.text().collect(), snippet))
    });
    results(hits)
        .map(Some)
        .context("DuckDuckGo did not return a readable list of results.")
}

fn mwmbl_results(bytes: &[u8]) -> Result<String> {
    const UNREADABLE: &str = "Mwmbl did not return a readable list of results.";
    let page: Value = serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!(UNREADABLE))?;
    let items = page.as_array().context(UNREADABLE)?;
    if items.is_empty() {
        return Ok("No results found.".into());
    }
    // Each highlighted word and the text around it are separate parts.
    let join = |parts: &Value| {
        parts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["value"].as_str())
            .collect()
    };
    let hits = items.iter().filter_map(|item| {
        let url = Url::parse(item["url"].as_str()?).ok()?;
        Some((url, join(&item["title"]), join(&item["extract"])))
    });
    results(hits).context(UNREADABLE)
}

fn results(items: impl Iterator<Item = (Url, String, String)>) -> Option<String> {
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for (url, title, snippet) in items {
        let title = text(&title, 200);
        if title.is_empty()
            || !matches!(url.scheme(), "https" | "http")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.as_str().len() > 2048
            || !seen.insert(url.clone())
        {
            continue;
        }
        let mut hit = format!("{}. {title}\n{url}", hits.len() + 1);
        if !snippet.is_empty() {
            hit.push('\n');
            hit.push_str(&text(&snippet, 600));
        }
        hits.push(hit);
        if hits.len() == RESULTS {
            break;
        }
    }
    (!hits.is_empty()).then(|| hits.join("\n\n"))
}

fn text(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text = visible(&text);
    if let Some((at, _)) = text.char_indices().nth(limit) {
        text.truncate(at);
        text.push('…');
    }
    text
}

/// Unwrap DuckDuckGo's result links without following them.
fn destination(href: &str) -> Option<Url> {
    let mut url = if href.starts_with('/') {
        Url::parse(DUCKDUCKGO).ok()?.join(href).ok()?
    } else {
        Url::parse(href).ok()?
    };
    if matches!(
        url.host_str(),
        Some("duckduckgo.com" | "html.duckduckgo.com")
    ) && url.path() == "/l/"
    {
        let (_, target) = url.query_pairs().find(|(key, _)| key == "uddg")?;
        url = Url::parse(&target).ok()?;
    }
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn only_distinct_web_results_in_rank_order() {
        let page = r#"
            <div class="result result--ad"><a class="result__a" href="https://ad.test">Ad</a></div>
            <div class="result web-result">
              <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fa.test%2Fx%3Fa%3D1%26b%3D2&amp;rut=fake">A &amp; B</a>
              <a class="result__snippet">Some <b>bold</b>   words. &lt;code&gt;</a>
            </div>
            <div class="result"><a class="result__a" href="https://a.test/x?a=1&amp;b=2">Again</a></div>
            <div class="result"><a class="result__a" href="/l/?uddg=file%3A%2F%2F%2Ftmp">File</a></div>
            <div class="result"><a class="result__a" href="javascript:bad()">Script</a></div>
            <div class="result"><a class="result__a" href="https://other.test@a.test/">Disguised</a></div>
            <div class="result"><a class="result__a" href="https://b.test/">B</a></div>"#;
        assert_eq!(
            html_results(page).unwrap().unwrap(),
            "1. A & B\nhttps://a.test/x?a=1&b=2\nSome bold words. <code>\n\n2. B\nhttps://b.test/"
        );
        assert!(html_results("<html>unexpected response</html>").is_err());
    }

    #[test]
    fn titles_snippets_and_result_count_are_bounded() {
        let long = "é".repeat(1000);
        let page: String = (0..20).map(|i| format!(
            "<div class='result'><a class='result__a' href='https://a.test/{i}'>{long}</a><div class='result__snippet'>{long}</div></div>"
        )).collect();
        let found = html_results(&page).unwrap().unwrap();
        assert_eq!(found.matches("https://").count(), RESULTS);
        assert_eq!(found.matches('…').count(), RESULTS * 2);
        assert!(!found.contains(&long));
    }

    /// A single response per engine. A second request is never expected unless
    /// the first engine explicitly blocks us.
    async fn scripted(first: (u16, &str), fallback: Option<(u16, &str)>) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let duck = format!("{base}/html/");
        let mwmbl = format!("{base}/search/");
        let server = async {
            let requests = ["html/?q", "search/?s"];
            for (path, (status, body)) in requests
                .into_iter()
                .zip([first].into_iter().chain(fallback))
            {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut request = String::new();
                while socket.read_line(&mut request).await.unwrap() > 2 {}
                let expected = format!("GET /{path}=Rust+%26+C%2B%2B%23 HTTP/1.1\r\n");
                assert!(request.starts_with(&expected), "{request}");
                let headers = request.to_ascii_lowercase();
                assert!(!headers.contains("authorization") && !headers.contains("cookie"));
                let reply = format!(
                    "HTTP/1.1 {status} Test\r\nConnection: close\r\nLocation: {base}/private\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        };
        let run = async { tokio::join!(search(&duck, &mwmbl, "Rust & C++#"), server) };
        tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn only_a_block_sends_the_same_query_to_mwmbl_once() {
        let data = r#"[
            {"url":"file:///tmp", "title":[{"value":"Bad"}]},
            {"url":"https://user:pass@a.test", "title":[{"value":"Bad"}]},
            {"url":"https://a.test", "title":[{"value":"Rust"},{"value":" docs"}],
             "extract":[{"value":"Try "},{"value":"Vec","is_bold":true},{"value":"."}]},
            {"url":"https://a.test/", "title":[{"value":"Duplicate"}]}
        ]"#;
        for blocked in [
            (202, "private"),
            (403, "private"),
            (429, "private"),
            (200, "<form id='challenge-form'>private</form>"),
        ] {
            let result = scripted(blocked, Some((200, data))).await.unwrap();
            assert!(result.starts_with("Results from Mwmbl"));
            assert_eq!(
                result.split_once("\n\n").unwrap().1,
                "1. Rust docs\nhttps://a.test/\nTry Vec."
            );
        }
        let result = scripted((200, "<span class='no-results'>None</span>"), None)
            .await
            .unwrap();
        assert_eq!(result, "No results found.");
        let page = "<div class='result'><a class='result__a' href='https://a.test'>A</a></div>";
        assert_eq!(
            scripted((200, page), None).await.unwrap(),
            "1. A\nhttps://a.test/"
        );
    }

    #[tokio::test]
    async fn neither_search_follows_redirects_or_echoes_an_error_page() {
        let found = scripted((302, "private"), None).await;
        assert_eq!(
            found.unwrap_err().to_string(),
            "DuckDuckGo returned HTTP 302."
        );
        for failure in [(302, "private"), (429, "private"), (200, "private")] {
            let error = scripted((202, "private"), Some(failure)).await.unwrap_err();
            let why = format!("{error:#}");
            assert!(why.contains("DuckDuckGo") && why.contains("Mwmbl"), "{why}");
            assert!(!why.contains("private") && !why.contains("Rust"), "{why}");
        }
        assert_eq!(mwmbl_results(b"[]").unwrap(), "No results found.");
    }
}
