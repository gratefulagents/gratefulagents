//! Notifications, which reach a phone while the page is closed there too. A
//! place gives them straight to the push service of the phone's browser, which
//! is Apple's for an iPhone. That wakes the phone, and cannot read them: each
//! is sealed for the one browser (RFC 8030, 8291 and 8292).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::{Code, Error, News, Result};
use aws_lc_rs::aead::{AES_128_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::agreement::{ECDH_P256, PrivateKey, UnparsedPublicKey, agree};
use aws_lc_rs::error::Unspecified;
use aws_lc_rs::hkdf::{HKDF_SHA256, Salt};
use aws_lc_rs::rand::{self, SystemRandom};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64;
use reqwest::{Client, StatusCode, Url, header, redirect};
use runner_core::tools::visible;
use runner_core::words::quoted;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::news::Heard;

/// The push services that browsers use. Nothing goes anywhere else.
pub const SERVICES: [&str; 4] = [
    "https://*.push.apple.com",
    "https://fcm.googleapis.com",
    "https://*.push.services.mozilla.com",
    "https://*.notify.windows.com",
];
/// Whom they can turn to about what is sent, as they ask to be told.
const CONTACT: &str = "https://github.com/gratefulagents/gratefulagents";
/// How long they keep one for a phone that is off.
pub(crate) const KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long they may take to answer.
const PATIENCE: Duration = Duration::from_secs(20);
/// For how many seconds what says who sends is good, and is used. Apple takes
/// none that is good for more than a day, or that is new each time.
const GOOD_FOR: u64 = 12 * 60 * 60;
const USED_FOR: u64 = 6 * 60 * 60;
/// The most there may be in one, sealed, and how many runs it names besides
/// its own so that it stays below that.
const RECORD: u32 = 4096;
const NAMED: usize = 20;

/// How to reach one browser, as it says itself.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// Where its push service takes what is for it.
    endpoint: String,
    keys: Keys,
    /// Where the page is, as `https://my-mac.example.ts.net:47319`.
    page: String,
    #[serde(default)]
    pub(crate) wants: Wants,
}

/// What the user wants to hear there: when a run asks them something, is done,
/// or ended any other way that is not their doing.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Wants {
    asks: bool,
    done: bool,
    failed: bool,
    /// And with it what the run says, which a locked phone may show too.
    says: bool,
}

impl Default for Wants {
    fn default() -> Self {
        Self {
            asks: true,
            done: true,
            failed: true,
            says: true,
        }
    }
}

impl Wants {
    /// What to tell of a run that `says` this, if anything.
    pub fn told(&self, news: News, says: Option<&str>) -> Option<String> {
        let wanted = match news {
            News::Asks => self.asks,
            News::Done => self.done,
            News::Failed | News::Interrupted | News::Limit => self.failed,
        };
        wanted.then(|| news.told(says.filter(|_| self.says)))
    }
}

/// What only it can open is sealed with, in base64.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Keys {
    p256dh: String,
    auth: String,
}

/// What a phone is to show.
pub(crate) struct Notification<'a> {
    pub title: &'a str,
    pub body: &'a str,
    /// The run it is about, which a tap opens. A later one about the same run
    /// takes its place.
    pub run: Option<&'a str>,
}

impl Notification<'_> {
    /// As a newer Safari shows it by itself, opening `navigate` once it is
    /// tapped. Elsewhere, and because it is `mutable`, it gets to `worker.js`.
    /// With it goes which runs have `news`, to count them on the app's icon and
    /// to take away what was said of the others.
    fn message(&self, page: &str, news: &[String]) -> String {
        let run = self.run.unwrap_or_default();
        let mut shown = json!({
            "title": visible(self.title),
            "body": self.body,
            "navigate": format!("{page}/#/{run}"),
            "tag": run,
        });
        let mut message = json!({"web_push": 8030});
        // Newer Safaris read these two out here and older ones in there, where
        // the count has to be text.
        for place in [&mut shown, &mut message] {
            place["mutable"] = true.into();
            if self.run.is_some() {
                place["app_badge"] = news.len().to_string().into();
            }
        }
        if self.run.is_some() && news.len() <= NAMED {
            shown["data"] = json!({ "news": news });
        }
        message["notification"] = shown;
        message.to_string()
    }
}

/// What sends the notifications of one place.
pub struct Push {
    http: Client,
    key: EcdsaKeyPair,
    services: Vec<String>,
    /// What tells each push service who sends, and since when, in seconds
    /// since 1970.
    signed: Mutex<HashMap<String, (u64, String)>>,
    /// Shared with all that is being told for the first time.
    telling: Arc<()>,
    pub(crate) heard: Heard,
}

impl Push {
    /// A key for [`Push::new`]. A place keeps the same one, as a browser takes
    /// only what is signed with the one it was told.
    pub fn new_key() -> Vec<u8> {
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random);
        let key = key.expect("the system has random numbers");
        key.as_ref().to_vec()
    }

    /// `services` are those it may send through, as [`SERVICES`] says them.
    pub fn new(key: &[u8], services: Vec<String>) -> Result<Self> {
        let http = Client::builder()
            .redirect(redirect::Policy::none())
            .timeout(PATIENCE);
        Ok(Self {
            http: http.build().map_err(Error::internal)?,
            key: EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, key)
                .map_err(Error::internal)?,
            services,
            signed: Mutex::default(),
            telling: Arc::default(),
            heard: Heard::default(),
        })
    }

    /// The public half of the key, as browsers are told it.
    pub(crate) fn key(&self) -> String {
        BASE64.encode(self.key.public_key())
    }

    /// Whether something is being told that nobody would hear if this went
    /// away now.
    pub fn is_telling(&self) -> bool {
        Arc::strong_count(&self.telling) > 1
    }

    /// Something is being told for as long as this is kept.
    pub(crate) fn telling(&self) -> Arc<()> {
        self.telling.clone()
    }

    /// Have the browser `to` show `what`. [`Code::NotFound`] if it takes no
    /// more from here, as when the user forbade it there.
    pub(crate) async fn send(&self, to: &Subscription, what: &Notification<'_>) -> Result<()> {
        let url = self.known(&to.endpoint)?;
        let host = url.host_str().unwrap_or_default().to_owned();
        let message = what.message(&to.page, &self.heard.news());
        let sealed = seal(&message, &to.keys).map_err(|_| {
            let message = "This browser’s keys for notifications are not valid.";
            Error::new(Code::BadRequest, message)
        })?;
        let signed = self.signed(&url.origin().ascii_serialization());
        let mut request = self
            .http
            .post(url)
            .header("ttl", KEPT.as_secs())
            .header("urgency", "high")
            .header(header::CONTENT_ENCODING, "aes128gcm")
            .header(
                header::AUTHORIZATION,
                format!("vapid t={signed}, k={}", self.key()),
            );
        if let Some(run) = what.run {
            request = request.header("topic", run.replace('-', ""));
        }
        let away = || {
            let message = format!("{host}, which passes notifications on, can’t be reached now.");
            Error::new(Code::Unavailable, message)
        };
        let answer = request.body(sealed).send().await.map_err(|_| away())?;
        match answer.status() {
            status if status.is_success() => Ok(()),
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                let message = format!("{host} knows this device no longer.");
                Err(Error::new(Code::NotFound, message))
            }
            StatusCode::TOO_MANY_REQUESTS => Err(away()),
            status if status.is_server_error() => Err(away()),
            status => {
                let why = quoted(&visible(&answer.text().await.unwrap_or_default()));
                let why: String = why.chars().take(200).collect();
                let message = format!("{host} refused a notification: {status} {why}");
                Err(Error::new(Code::Internal, message))
            }
        }
    }

    /// `endpoint`, if it is at one of the push services.
    fn known(&self, endpoint: &str) -> Result<Url> {
        let url = Url::parse(endpoint).ok().filter(|url| {
            let origin = url.origin().ascii_serialization();
            self.services
                .iter()
                .any(|service| match service.split_once('*') {
                    Some((start, end)) => origin.starts_with(start) && origin.ends_with(end),
                    None => origin == *service,
                })
        });
        url.ok_or_else(|| {
            let message = "This browser gets its notifications from a service that is not known \
                           here. Safari, Chrome, Firefox and Edge work.";
            Error::new(Code::BadRequest, message)
        })
    }

    /// What tells the push service at `origin` who sends.
    fn signed(&self, origin: &str) -> String {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.unwrap_or_default().as_secs();
        let mut signed = self.signed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((since, token)) = signed.get(origin)
            && (*since..since + USED_FOR).contains(&now)
        {
            return token.clone();
        }
        let head = json!({"typ": "JWT", "alg": "ES256"});
        let claims = json!({"aud": origin, "exp": now + GOOD_FOR, "sub": CONTACT});
        let [head, claims] = [head, claims].map(|part| BASE64.encode(part.to_string()));
        let text = format!("{head}.{claims}");
        let signature = self.key.sign(&SystemRandom::new(), text.as_bytes());
        let signature = signature.expect("the key was checked");
        let token = format!("{text}.{}", BASE64.encode(signature));
        signed.insert(origin.into(), (now, token.clone()));
        token
    }
}

/// `text`, as only the browser with `keys` can read it.
fn seal(text: &str, keys: &Keys) -> Result<Vec<u8>, Unspecified> {
    let bytes = |text: &String| BASE64.decode(text).map_err(|_| Unspecified);
    let mut salt = [0; 16];
    rand::fill(&mut salt)?;
    let ours = PrivateKey::generate(&ECDH_P256)?;
    seal_with(
        text,
        &bytes(&keys.p256dh)?,
        &bytes(&keys.auth)?,
        &ours,
        &salt,
    )
}

fn seal_with(
    text: &str,
    theirs: &[u8],
    auth: &[u8],
    ours: &PrivateKey,
    salt: &[u8; 16],
) -> Result<Vec<u8>, Unspecified> {
    let public = ours.compute_public_key()?;
    let public = public.as_ref();
    let mut shared = [0; 32];
    let peer = UnparsedPublicKey::new(&ECDH_P256, theirs);
    agree(ours, peer, Unspecified, |secret| {
        let info = [b"WebPush: info\0", theirs, public];
        let secret = Salt::new(HKDF_SHA256, auth).extract(secret);
        secret.expand(&info, HKDF_SHA256)?.fill(&mut shared)
    })?;
    let secret = Salt::new(HKDF_SHA256, salt).extract(&shared);
    let key = secret.expand(&[b"Content-Encoding: aes128gcm\0"], &AES_128_GCM)?;
    let key = LessSafeKey::new(UnboundKey::from(key));
    let mut nonce = [0; 32];
    let whole = secret.expand(&[b"Content-Encoding: nonce\0"], HKDF_SHA256)?;
    whole.fill(&mut nonce)?;
    let nonce = Nonce::try_assume_unique_for_key(&nonce[..NONCE_LEN])?;
    // It ends with what says that nothing follows.
    let mut sealed = [text.as_bytes(), &[2]].concat();
    key.seal_in_place_append_tag(nonce, Aad::empty(), &mut sealed)?;
    let size = [public.len() as u8];
    Ok([salt, &RECORD.to_be_bytes()[..], &size, public, &sealed].concat())
}

#[cfg(test)]
mod tests {
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
    use serde_json::Value;

    use super::*;

    fn push() -> Push {
        Push::new(&Push::new_key(), SERVICES.map(Into::into).into()).unwrap()
    }

    fn bytes(text: &str) -> Vec<u8> {
        BASE64.decode(text).unwrap()
    }

    /// The example in RFC 8291.
    #[test]
    fn what_is_sealed_is_as_browsers_open_it() {
        let ours = bytes("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        let sealed = seal_with(
            "When I grow up, I want to be a watermelon",
            &bytes(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNto\
                 IAiw4",
            ),
            &bytes("BTBZMqHH6r4Tts7J_aSIgg"),
            &PrivateKey::from_private_key(&ECDH_P256, &ours).unwrap(),
            &bytes("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap(),
        );
        assert_eq!(
            BASE64.encode(sealed.unwrap()),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocIn\
             mYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNW\
             QexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn the_longest_message_fits() {
        let run = "0199f3a4-7c1e-7b52-9d0a-5e8f1c2b3a4d";
        let what = Notification {
            title: &"\u{202e}".repeat(80),
            body: &"\u{1f600}".repeat(260),
            run: Some(run),
        };
        let page = format!("https://{}.ts.net:47319", "a".repeat(120));
        for count in [NAMED, 1000] {
            let message = what.message(&page, &vec![run.into(); count]);
            let ours = PrivateKey::generate(&ECDH_P256).unwrap();
            let keys = Keys {
                p256dh: BASE64.encode(ours.compute_public_key().unwrap()),
                auth: BASE64.encode([0; 16]),
            };
            let sealed = seal(&message, &keys).unwrap();
            assert!(sealed.len() < RECORD as usize, "{}", sealed.len());
        }
    }

    #[test]
    fn a_phone_hears_what_its_user_chose() {
        let wants = |json: Value| serde_json::from_value::<Wants>(json).unwrap();
        let says = Some("No network");
        // One that was let in before there was a choice has said nothing.
        let all = wants(json!({}));
        let told = |news: News| Some(news.told(says));
        for news in [News::Asks, News::Done, News::Failed, News::Limit] {
            assert_eq!(all.told(news, says), told(news));
        }
        let some = wants(json!({"done": false, "says": false}));
        assert_eq!(some.told(News::Done, says), None);
        assert_eq!(some.told(News::Failed, says), Some("Failed.".into()));
        let some = wants(json!({"asks": false, "failed": false}));
        assert_eq!(some.told(News::Asks, says), None);
        assert_eq!(some.told(News::Interrupted, says), None);
        assert_eq!(some.told(News::Done, says), told(News::Done));
    }

    #[test]
    fn a_push_service_is_told_who_sends() {
        let push = push();
        let signed = push.signed("https://web.push.apple.com");
        let (text, signature) = signed.rsplit_once('.').unwrap();
        let key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, bytes(&push.key()));
        key.verify(text.as_bytes(), &bytes(signature)).unwrap();
        let parts = text.split('.').map(|part| {
            let part: Value = serde_json::from_slice(&bytes(part)).unwrap();
            part
        });
        let [head, claims] = parts.collect::<Vec<_>>().try_into().unwrap();
        assert_eq!(head, json!({"typ": "JWT", "alg": "ES256"}));
        assert_eq!(claims["aud"], "https://web.push.apple.com");
        assert!(claims["sub"].as_str().unwrap().starts_with("https://"));
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let left = claims["exp"].as_u64().unwrap() - now.as_secs();
        assert!((60 * 60..24 * 60 * 60).contains(&left), "{left}");

        // Each has its own, which it is given again.
        assert_eq!(push.signed("https://web.push.apple.com"), signed);
        assert_ne!(push.signed("https://fcm.googleapis.com"), signed);
        // One from before the clock was set right is of no use.
        push.signed
            .lock()
            .unwrap()
            .values_mut()
            .for_each(|(since, token)| {
                *since += GOOD_FOR;
                token.clear();
            });
        assert!(!push.signed("https://web.push.apple.com").is_empty());
    }

    #[test]
    fn notifications_go_only_to_the_push_services_of_browsers() {
        let push = push();
        for (endpoint, known) in [
            ("https://web.push.apple.com/QGuKyN", true),
            ("https://fcm.googleapis.com/fcm/send/abc:def", true),
            (
                "https://updates.push.services.mozilla.com/wpush/v2/gAA",
                true,
            ),
            ("https://wns2-par02p.notify.windows.com/w/?token=BQ", true),
            ("http://web.push.apple.com/QGuKyN", false),
            ("https://web.push.apple.com:8443/QGuKyN", false),
            ("https://push.apple.com.example.test/QGuKyN", false),
            ("https://example.test/#.push.apple.com", false),
            ("https://example.test@fcm.googleapis.com.test/", false),
            ("https://127.0.0.1/", false),
            ("web.push.apple.com", false),
        ] {
            assert_eq!(push.known(endpoint).is_ok(), known, "{endpoint}");
        }
    }
}
