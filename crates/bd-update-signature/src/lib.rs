//! Both signatures over the exact manifest bytes are mandatory. There is no
//! algorithm selection, key discovery, or fallback controlled by the server.
use ml_dsa::{KeyInit, MlDsa65, Signature, VerifyingKey};
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

/// Uncompressed X9.63 P-256 point followed by the raw ML-DSA-65 public key.
pub const PUBLIC_KEY: &[u8] = include_bytes!("../update-v1.pub");
const P256_KEY_LEN: usize = 65;
const P256_SIG_LEN: usize = 64;
const PUBLIC_KEY_LEN: usize = P256_KEY_LEN + 1952;
/// P-256 r || s, then the FIPS 204 signature.
pub const SIGNATURE_LEN: usize = P256_SIG_LEN + 3309;
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const CONTEXT: &[u8] = b"BetterDrive updates v1";

pub fn verify(manifest: &[u8], signature: &[u8]) -> Result<(), &'static str> {
    verify_with_key(manifest, signature, PUBLIC_KEY)
}

/// The caller must supply a locally trusted key pair, never network data.
pub fn verify_with_key(manifest: &[u8], signature: &[u8], public_key: &[u8]) -> Result<(), &'static str> {
    if manifest.is_empty() || manifest.len() > MAX_MANIFEST_BYTES {
        return Err("invalid size for BetterDrive update manifest");
    }
    if public_key.len() != PUBLIC_KEY_LEN || signature.len() != SIGNATURE_LEN {
        return Err("invalid BetterDrive update signature or key length");
    }
    let (ec_key, pq_key) = public_key.split_at(P256_KEY_LEN);
    let (ec_sig, pq_sig) = signature.split_at(P256_SIG_LEN);
    let message = [CONTEXT, b"\0", manifest].concat();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, ec_key)
        .verify(&message, ec_sig)
        .map_err(|_| "invalid P-256 update signature")?;
    let key = VerifyingKey::<MlDsa65>::new_from_slice(pq_key).map_err(|_| "invalid ML-DSA-65 update key")?;
    let sig = Signature::<MlDsa65>::try_from(pq_sig).map_err(|_| "malformed ML-DSA-65 update signature")?;
    if !key.verify_with_context(manifest, CONTEXT, &sig) {
        return Err("invalid ML-DSA-65 update signature");
    }
    Ok(())
}

#[cfg(any(test, feature = "test-signing"))]
pub mod testing {
    use super::*;
    use ml_dsa::{ExpandedSigningKey, Seed};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    use std::sync::OnceLock;

    /// Ephemeral keys shared by the test process only. No production key access.
    pub fn sign(manifest: &[u8]) -> (Vec<u8>, Vec<u8>) {
        static KEYS: OnceLock<(EcdsaKeyPair, ExpandedSigningKey<MlDsa65>)> = OnceLock::new();
        let rng = SystemRandom::new();
        let (ec, pq) = KEYS.get_or_init(|| {
            let alg = &ECDSA_P256_SHA256_FIXED_SIGNING;
            let der = EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
            let mut seed = Seed::default();
            rng.fill(&mut seed).unwrap();
            (
                EcdsaKeyPair::from_pkcs8(alg, der.as_ref(), &rng).unwrap(),
                ExpandedSigningKey::from_seed(&seed),
            )
        });
        let message = [CONTEXT, b"\0", manifest].concat();
        let mut signature = ec.sign(&rng, &message).unwrap().as_ref().to_vec();
        signature.extend_from_slice(&pq.sign_deterministic(manifest, CONTEXT).unwrap().encode());
        let mut key = ec.public_key().as_ref().to_vec();
        key.extend_from_slice(&pq.verifying_key().encode());
        (key, signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_signatures_must_be_present_valid_and_from_the_pinned_keys() {
        let raw = br#"{"version":"1.0.0"}"#;
        let (key, sig) = testing::sign(raw);
        assert_eq!(PUBLIC_KEY.len(), PUBLIC_KEY_LEN);
        assert!(verify_with_key(raw, &sig, &key).is_ok());
        assert!(verify(raw, &sig).is_err());
        assert!(verify_with_key(b"{}", &sig, &key).is_err());
        assert!(verify_with_key(raw, &sig[..P256_SIG_LEN], &key).is_err());
        assert!(verify_with_key(raw, &sig[P256_SIG_LEN..], &key).is_err());
        assert!(verify_with_key(raw, &sig, &key[1..]).is_err());
        for offset in [0, P256_SIG_LEN, SIGNATURE_LEN - 1] {
            let mut changed = sig.clone();
            changed[offset] ^= 1;
            assert!(verify_with_key(raw, &changed, &key).is_err());
        }
    }
}
