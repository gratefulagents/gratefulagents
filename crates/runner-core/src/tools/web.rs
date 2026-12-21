//! Search without the model's sign-in. Only the query goes to DuckDuckGo;
//! neither a redirect nor a result can send the runner anywhere else.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use reqwest::{Client, StatusCode, redirect};
use scraper::{ElementRef, Html, Selector};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{Call, Reach, ToolStatus, Tools, visible};

pub(super) const TOOL: &str = "web_search";
pub(super) const MAX_QUERY: usize = 512;
const SEARCH: &str = "https://html.duckduckgo.com/html/";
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
        result = search(SEARCH, query) => Ok((ToolStatus::Ok, result?)),
    }
}

async fn search(endpoint: &str, query: &str) -> Result<String> {
    let mut url = Url::parse(endpoint)?;
    url.query_pairs_mut().append_pair("q", query);
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .user_agent("Grateful/0.1")
        .build()?;
    // Request errors may include the URL, and error pages may echo the query.
    let failed = |error: reqwest::Error| match error.is_timeout() {
        true => anyhow::anyhow!("DuckDuckGo took too long to answer."),
        false => anyhow::anyhow!("Could not get search results from DuckDuckGo."),
    };
    let mut response = client.get(url).send().await.map_err(failed)?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::ACCEPTED | StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            bail!("DuckDuckGo blocked this search. Try again later.")
        }
        status => bail!("DuckDuckGo returned HTTP {}.", status.as_u16()),
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_BYTES,
            "The search response was too large."
        );
        bytes.extend_from_slice(&chunk);
    }
    results(&String::from_utf8_lossy(&bytes))
}

fn results(html: &str) -> Result<String> {
    let page = Html::parse_document(html);
    let selector = |css| Selector::parse(css).expect("valid search selector");
    let title = selector("a.result__a[href]");
    let snippet = selector(".result__snippet");
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for item in page.select(&selector(".result:not(.result--ad)")) {
        let Some(link) = item.select(&title).next() else {
            continue;
        };
        let Some(url) = link.attr("href").and_then(destination) else {
            continue;
        };
        let title = text(link, 200);
        if title.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let mut hit = format!("{}. {title}\n{url}", hits.len() + 1);
        if let Some(part) = item.select(&snippet).next() {
            hit.push('\n');
            hit.push_str(&text(part, 600));
        }
        hits.push(hit);
        if hits.len() == RESULTS {
            break;
        }
    }
    if !hits.is_empty() {
        return Ok(hits.join("\n\n"));
    }
    if page.select(&selector(".no-results")).next().is_some() {
        return Ok("No results found.".into());
    }
    bail!("DuckDuckGo did not return a readable list of results.")
}

fn text(element: ElementRef<'_>, limit: usize) -> String {
    let text = element.text().collect::<String>();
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
        Url::parse(SEARCH).ok()?.join(href).ok()?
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
    (matches!(url.scheme(), "https" | "http")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.as_str().len() <= 2048)
        .then_some(url)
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
            results(page).unwrap(),
            "1. A & B\nhttps://a.test/x?a=1&b=2\nSome bold words. <code>\n\n2. B\nhttps://b.test/"
        );
        assert!(results("<form id='challenge-form'>try again</form>").is_err());
        assert_eq!(
            results("<span class='no-results'>None</span>").unwrap(),
            "No results found."
        );
    }

    #[test]
    fn titles_snippets_and_result_count_are_bounded() {
        let long = "é".repeat(1000);
        let page: String = (0..20).map(|i| format!(
            "<div class='result'><a class='result__a' href='https://a.test/{i}'>{long}</a><div class='result__snippet'>{long}</div></div>"
        )).collect();
        let found = results(&page).unwrap();
        assert_eq!(found.matches("https://").count(), RESULTS);
        assert_eq!(found.matches('…').count(), RESULTS * 2);
        assert!(!found.contains(&long));
    }

    #[tokio::test]
    async fn search_sends_only_the_query_and_does_not_follow_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/html/", listener.local_addr().unwrap());
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            while socket.read_line(&mut request).await.unwrap() > 2 {}
            assert!(
                request.starts_with("GET /html/?q=Rust+%26+C%2B%2B%23 HTTP/1.1\r\n"),
                "{request}"
            );
            let headers = request.to_ascii_lowercase();
            assert!(!headers.contains("authorization") && !headers.contains("cookie"));
            let reply = format!(
                "HTTP/1.1 302 Found\r\nLocation: {url}private\r\nContent-Length: 7\r\n\r\nprivate"
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        };
        let (found, ()) = tokio::join!(search(&url, "Rust & C++#"), server);
        assert_eq!(
            found.unwrap_err().to_string(),
            "DuckDuckGo returned HTTP 302."
        );
    }
}
