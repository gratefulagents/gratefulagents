//! The page, compiled into the program as `npm run build` made it in
//! `crates/remote/web`.

use std::io::Write as _;
use std::sync::{LazyLock, OnceLock};

use aws_lc_rs::digest::{Context, SHA256, digest};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;

use crate::hex;

const HTML: &str = include_str!("page/index.html");
/// The rest of it, by the address and the type of each.
macro_rules! files {
    ($($name:literal: $kind:literal),* $(,)?) => {
        [$((concat!("/", $name), $kind, include_bytes!(concat!("page/", $name)))),*]
    };
}
const FILES: [(&str, &str, &[u8]); 9] = files![
    "app.css": "text/css",
    "app.js": "text/javascript",
    "paint.js": "text/javascript",
    "worker.js": "text/javascript",
    "app.webmanifest": "application/manifest+json",
    "favicon.ico": "image/x-icon",
    "icon.png": "image/png",
    "icon-192.png": "image/png",
    "icon-large.png": "image/png",
];

/// Which build of the page this is. One can stay open on a phone for days, so
/// it is told when there is another.
pub fn build() -> &'static str {
    static BUILD: LazyLock<String> = LazyLock::new(|| {
        let mut all = Context::new(&SHA256);
        all.update(HTML.as_bytes());
        FILES.iter().for_each(|(_, _, file)| all.update(file));
        hex(&all.finish().as_ref()[..8])
    });
    &BUILD
}

pub fn router() -> Router {
    static SERVED: LazyLock<Vec<Served>> = LazyLock::new(|| {
        let html = HTML.replace("{build}", build());
        let html = Served::new("/", "text/html; charset=utf-8", html.into());
        let files = FILES.into_iter();
        let files = files.map(|(at, kind, file)| Served::new(at, kind, Bytes::from_static(file)));
        [html].into_iter().chain(files).collect()
    });
    SERVED.iter().fold(Router::new(), |page, file| {
        let answer = async move |asked: HeaderMap| file.answer(&asked);
        page.route(file.at, get(answer))
    })
}

struct Served {
    at: &'static str,
    kind: &'static str,
    file: Bytes,
    /// Tells it from any other, so that a browser that has it loads nothing.
    tag: HeaderValue,
    /// It in fewer bytes, once one takes it like that.
    small: OnceLock<Bytes>,
}

impl Served {
    fn new(at: &'static str, kind: &'static str, file: Bytes) -> Self {
        let tag = format!("W/\"{}\"", hex(&digest(&SHA256, &file).as_ref()[..8]));
        Self {
            at,
            kind,
            tag: HeaderValue::from_str(&tag).expect("hex is plain letters"),
            file,
            small: OnceLock::new(),
        }
    }

    fn answer(&self, asked: &HeaderMap) -> Response {
        let mut response = Response::new(Body::empty());
        let headers = response.headers_mut();
        headers.insert(header::ETAG, self.tag.clone());
        // It is asked for each time, and `worker.ts` keeps it for when the
        // place cannot be reached.
        for (name, value) in [
            (header::CACHE_CONTROL, "no-cache"),
            (header::VARY, "accept-encoding"),
            (header::CONTENT_TYPE, self.kind),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        if asked.get(header::IF_NONE_MATCH) == Some(&self.tag) {
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            return response;
        }
        let takes = asked.get(header::ACCEPT_ENCODING);
        let takes = takes.and_then(|takes| takes.to_str().ok());
        // Images are as small as they get.
        let small =
            !self.kind.starts_with("image/") && takes.is_some_and(|takes| takes.contains("gzip"));
        let file = match small {
            true => {
                headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
                self.small.get_or_init(|| gzipped(&self.file))
            }
            false => &self.file,
        };
        *response.body_mut() = Body::from(file.clone());
        response
    }
}

fn gzipped(file: &[u8]) -> Bytes {
    let mut small = GzEncoder::new(Vec::new(), Compression::best());
    let written = small.write_all(file).and_then(|()| small.finish());
    written.expect("memory takes all that is written").into()
}
