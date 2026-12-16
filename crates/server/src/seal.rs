//! Tokens as the database holds them: encrypted, under a key it never sees.

use anyhow::{Context as _, anyhow};
use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// The key that seals the tokens in the database: 32 bytes.
pub struct TokenKey([u8; 32]);

impl TokenKey {
    /// The key written in base64.
    pub fn from_base64(text: &str) -> anyhow::Result<Self> {
        let bytes = STANDARD
            .decode(text.trim())
            .context("the token key is not base64")?;
        let key = bytes
            .try_into()
            .map_err(|_| anyhow!("the token key has to be 32 bytes"))?;
        Ok(Self(key))
    }
}

impl std::fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenKey(..)")
    }
}

pub(crate) struct Sealer(RandomizedNonceKey);

impl Sealer {
    pub(crate) fn new(key: &TokenKey) -> anyhow::Result<Self> {
        RandomizedNonceKey::new(&AES_256_GCM, &key.0)
            .map(Self)
            .map_err(|_| anyhow!("the token key does not fit AES-256-GCM"))
    }

    /// `plain`, encrypted and signed: the nonce, then the ciphertext and tag.
    /// `what` is signed with it, so one token cannot stand in for another.
    pub(crate) fn seal(&self, what: &str, plain: &str) -> Vec<u8> {
        let mut sealed = plain.as_bytes().to_vec();
        let nonce = self
            .0
            .seal_in_place_append_tag(Aad::from(what), &mut sealed)
            .expect("a token is small enough to seal");
        [nonce.as_ref().as_slice(), &sealed].concat()
    }

    pub(crate) fn open(&self, what: &str, sealed: &[u8]) -> Option<String> {
        let (nonce, sealed) = sealed.split_at_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut data = sealed.to_vec();
        let plain = self
            .0
            .open_in_place(nonce, Aad::from(what), &mut data)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_sealed_and_cannot_be_swapped_or_changed() {
        let sealer = Sealer::new(&TokenKey([7; 32])).unwrap();
        let sealed = sealer.seal("refresh", "refresh-secret");
        assert!(!sealed.windows(6).any(|part| part == b"secret"));
        assert_eq!(
            sealer.open("refresh", &sealed).as_deref(),
            Some("refresh-secret")
        );
        // Each seal differs, by its nonce.
        assert_ne!(sealer.seal("refresh", "refresh-secret"), sealed);
        assert_eq!(sealer.open("access", &sealed), None);
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(sealer.open("refresh", &changed), None);
        assert_eq!(sealer.open("refresh", &sealed[..5]), None);
        let other = Sealer::new(&TokenKey([8; 32])).unwrap();
        assert_eq!(other.open("refresh", &sealed), None);
    }

    #[test]
    fn a_key_is_32_bytes_of_base64() {
        assert!(TokenKey::from_base64(&STANDARD.encode([1; 32])).is_ok());
        assert!(TokenKey::from_base64(&STANDARD.encode([1; 16])).is_err());
        assert!(TokenKey::from_base64("not base64!").is_err());
        assert_eq!(format!("{:?}", TokenKey([1; 32])), "TokenKey(..)");
    }
}
