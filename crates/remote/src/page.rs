//! The page: plain HTML, CSS and JavaScript, compiled into the program.

use std::sync::LazyLock;

use aws_lc_rs::digest::{Context, SHA256};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::{MethodRouter, get};

use crate::hex;

const HTML: &str = include_str!("page/index.html");
/// The rest of it, by the address and the type of each.
macro_rules! files {
    ($($name:literal: $kind:literal),* $(,)?) => {
        [$((concat!("/", $name), $kind, include_bytes!(concat!("page/", $name)))),*]
    };
}
const FILES: [(&str, &str, &[u8]); 21] = files![
    "app.css": "text/css",
    "app.js": "text/javascript",
    "begin.js": "text/javascript",
    "changes.js": "text/javascript",
    "code.js": "text/javascript",
    "compose.js": "text/javascript",
    "dom.js": "text/javascript",
    "home.js": "text/javascript",
    "models.js": "text/javascript",
    "net.js": "text/javascript",
    "news.js": "text/javascript",
    "phone.js": "text/javascript",
    "route.js": "text/javascript",
    "run.js": "text/javascript",
    "sheet.js": "text/javascript",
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
    let html = HTML.replace("{build}", build());
    let html = serve("text/html; charset=utf-8", html.into());
    FILES
        .into_iter()
        .fold(Router::new().route("/", html), |page, (at, kind, file)| {
            page.route(at, serve(kind, Bytes::from_static(file)))
        })
}

fn serve(kind: &'static str, file: Bytes) -> MethodRouter {
    get(async move || {
        let mut response = Response::new(Body::from(file.clone()));
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
        // Kept by `worker.js` for when the place cannot be reached.
        let fresh = HeaderValue::from_static("no-cache");
        headers.insert(header::CACHE_CONTROL, fresh);
        response
    })
}
