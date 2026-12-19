use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use zeroize::Zeroizing;

// AWS-LC generates a fresh nonce for each AEAD operation. The wire format is
// ciphertext || 16-byte tag || 12-byte nonce for Redis values.
pub(crate) const OVERHEAD: usize = 16 + NONCE_LEN;

#[derive(Debug)]
pub(crate) struct Cipher(RandomizedNonceKey);

impl Cipher {
    fn new(key: &[u8]) -> anyhow::Result<Self> {
        RandomizedNonceKey::new(&AES_256_GCM_SIV, key)
            .map(Self)
            .map_err(|_| anyhow::anyhow!("could not initialize encryption"))
    }

    pub(crate) fn derive(domain: &'static str, secret: &[u8]) -> anyhow::Result<Self> {
        Self::new(Zeroizing::new(blake3::derive_key(domain, secret)).as_slice())
    }

    pub(crate) fn seal(&self, aad: &[u8], bytes: &mut Vec<u8>) -> Option<()> {
        let nonce = self
            .0
            .seal_in_place_append_tag(Aad::from(aad), bytes)
            .ok()?;
        bytes.extend_from_slice(nonce.as_ref());
        Some(())
    }

    pub(crate) fn open<'a>(&self, aad: &[u8], bytes: &'a mut [u8]) -> Option<&'a mut [u8]> {
        let (sealed, nonce) = bytes.split_at_mut(bytes.len().checked_sub(NONCE_LEN)?);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        self.0.open_in_place(nonce, Aad::from(aad), sealed).ok()
    }
}
