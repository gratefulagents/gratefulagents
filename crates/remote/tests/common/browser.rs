//! A phone's browser with a push service of its own, which opens what comes.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use aws_lc_rs::agreement::{ECDH_P256, PrivateKey, UnparsedPublicKey, agree};
use aws_lc_rs::hkdf::{HKDF_SHA256, Salt};
use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Where the page is, as far as the browser knows.
pub const PAGE: &str = "https://my-mac.example.ts.net:47319";
const AUTH: &[u8; 16] = b"sixteen bytes ok";

pub struct Browser {
    /// Where the push service listens.
    at: String,
    key: PrivateKey,
    /// What it answers.
    status: Arc<AtomicU16>,
    sent: mpsc::UnboundedReceiver<(HeaderMap, Bytes)>,
}

impl Browser {
    pub async fn open() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let status = Arc::new(AtomicU16::new(201));
        let (sender, sent) = mpsc::unbounded_channel();
        let answer = status.clone();
        let take = async move |headers: HeaderMap, body: Bytes| {
            // A test need not look.
            let _ = sender.send((headers, body));
            let status = StatusCode::from_u16(answer.load(Ordering::Relaxed));
            (status.unwrap(), r#"{"reason":"BecauseISaySo"}"#)
        };
        let router = Router::new().route("/phone", post(take));
        tokio::spawn(async move { axum::serve(listener, router).await });
        Self {
            at,
            key: PrivateKey::generate(&ECDH_P256).unwrap(),
            status,
            sent,
        }
    }

    /// How to reach it, as the page says that.
    pub fn subscription(&self) -> Value {
        let public = self.key.compute_public_key().unwrap();
        json!({
            "endpoint": format!("{}/phone", self.at),
            "expirationTime": null,
            "keys": {"p256dh": BASE64.encode(public), "auth": BASE64.encode(AUTH)},
            "page": PAGE,
        })
    }

    /// Have the push service answer with `status` from now on.
    pub fn answers(&self, status: u16) {
        self.status.store(status, Ordering::Relaxed);
    }

    /// The next message that comes, with its headers.
    pub async fn next(&mut self) -> (HeaderMap, Value) {
        let next = timeout(Duration::from_secs(20), self.sent.recv()).await;
        let (headers, sealed) = next.expect("a notification").unwrap();
        let message = serde_json::from_slice(&self.unseal(&sealed)).unwrap();
        (headers, message)
    }

    /// The title and the text of the next notification.
    pub async fn told(&mut self) -> (String, String) {
        let (_, message) = self.next().await;
        let part = |name| message["notification"][name].as_str().unwrap().to_owned();
        (part("title"), part("body"))
    }

    /// That nothing comes for a moment.
    pub async fn quiet(&mut self) {
        let next = timeout(Duration::from_millis(400), self.sent.recv()).await;
        assert!(next.is_err(), "a notification that nobody asked for");
    }

    /// The other half of what RFC 8291 says.
    fn unseal(&self, sealed: &[u8]) -> Vec<u8> {
        let (salt, rest) = sealed.split_at(16);
        let (size, rest) = rest.split_at(5);
        assert!(sealed.len() <= u32::from_be_bytes(size[..4].try_into().unwrap()) as usize);
        let (theirs, rest) = rest.split_at(size[4].into());
        let public = self.key.compute_public_key().unwrap();
        let mut shared = [0; 32];
        let peer = UnparsedPublicKey::new(&ECDH_P256, theirs);
        agree(&self.key, peer, (), |secret| {
            let info = [b"WebPush: info\0", public.as_ref(), theirs];
            let secret = Salt::new(HKDF_SHA256, AUTH).extract(secret);
            let secret = secret.expand(&info, HKDF_SHA256).unwrap();
            secret.fill(&mut shared).map_err(drop)
        })
        .unwrap();
        let secret = Salt::new(HKDF_SHA256, salt).extract(&shared);
        let key = secret.expand(&[b"Content-Encoding: aes128gcm\0"], &AES_128_GCM);
        let mut nonce = [0; 32];
        let info = [&b"Content-Encoding: nonce\0"[..]];
        let whole = secret.expand(&info, HKDF_SHA256).unwrap();
        whole.fill(&mut nonce).unwrap();
        let nonce = Nonce::try_assume_unique_for_key(&nonce[..12]).unwrap();
        let mut text = rest.to_vec();
        let key = LessSafeKey::new(UnboundKey::from(key.unwrap()));
        let text = key.open_in_place(nonce, Aad::empty(), &mut text).unwrap();
        text.strip_suffix(&[2]).expect("that it ends").to_vec()
    }
}
