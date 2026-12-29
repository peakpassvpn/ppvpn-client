//! RFC 9180 base-mode HPKE sealer backed by `ring` for `rustls` ECH (#1084).
//!
//! The workspace links `btls-sys` (BoringSSL) through `sail`, so enabling
//! `rustls`'s `aws-lc-rs` provider would introduce duplicate BoringSSL-derived
//! C symbols and bloat cross-compiled mobile builds. Implementing
//! [`rustls::crypto::hpke::Hpke`] on the existing `ring` crate keeps ECH
//! negotiation native in `rustls` without adding any C crypto library.

use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey, NONCE_LEN};
use ring::agreement;
use ring::hkdf;
use ring::rand::SystemRandom;
use rustls::client::{EchConfig, EchGreaseConfig, EchMode};
use rustls::crypto::hpke::{
    EncapsulatedSecret, Hpke, HpkeOpener, HpkePrivateKey, HpkePublicKey, HpkeSealer, HpkeSuite,
};
use rustls::internal::msgs::codec::Codec;
use rustls::internal::msgs::enums::{HpkeAead, HpkeKdf, HpkeKem};
use rustls::internal::msgs::handshake::HpkeSymmetricCipherSuite;
use rustls::pki_types::EchConfigListBytes;
use rustls::{Error, PeerIncompatible};
use zeroize::Zeroize;

const HPKE_VERSION_LABEL: &[u8] = b"HPKE-v1";
const SHA256_LEN: usize = 32;
const MODE_BASE: u8 = 0x00;

/// Supported RFC 9180 HPKE suites backed by `ring` (X25519 and P-256 KEMs with
/// HKDF-SHA256 and AES-128-GCM, AES-256-GCM, or ChaCha20-Poly1305).
pub(crate) static ALL_SUPPORTED_SUITES: &[&dyn Hpke] = &[
    DHKEM_X25519_HKDF_SHA256_AES_128,
    DHKEM_X25519_HKDF_SHA256_AES_256,
    DHKEM_X25519_HKDF_SHA256_CHACHA20_POLY1305,
    DHKEM_P256_HKDF_SHA256_AES_128,
    DHKEM_P256_HKDF_SHA256_AES_256,
    DHKEM_P256_HKDF_SHA256_CHACHA20_POLY1305,
];

pub(crate) static DHKEM_X25519_HKDF_SHA256_AES_128: &HpkeRing<16> = &HpkeRing {
    suite: HpkeSuite {
        kem: HpkeKem::DHKEM_X25519_HKDF_SHA256,
        sym: HpkeSymmetricCipherSuite {
            kdf_id: HpkeKdf::HKDF_SHA256,
            aead_id: HpkeAead::AES_128_GCM,
        },
    },
    agreement: &agreement::X25519,
    aead: &aead::AES_128_GCM,
};

pub(crate) static DHKEM_X25519_HKDF_SHA256_AES_256: &HpkeRing<32> = &HpkeRing {
    suite: HpkeSuite {
        kem: HpkeKem::DHKEM_X25519_HKDF_SHA256,
        sym: HpkeSymmetricCipherSuite {
            kdf_id: HpkeKdf::HKDF_SHA256,
            aead_id: HpkeAead::AES_256_GCM,
        },
    },
    agreement: &agreement::X25519,
    aead: &aead::AES_256_GCM,
};

pub(crate) static DHKEM_X25519_HKDF_SHA256_CHACHA20_POLY1305: &HpkeRing<32> = &HpkeRing {
    suite: HpkeSuite {
        kem: HpkeKem::DHKEM_X25519_HKDF_SHA256,
        sym: HpkeSymmetricCipherSuite {
            kdf_id: HpkeKdf::HKDF_SHA256,
            aead_id: HpkeAead::CHACHA20_POLY_1305,
        },
    },
    agreement: &agreement::X25519,
    aead: &aead::CHACHA20_POLY1305,
};

pub(crate) static DHKEM_P256_HKDF_SHA256_AES_128: &HpkeRing<16> = &HpkeRing {
    suite: HpkeSuite {
        kem: HpkeKem::DHKEM_P256_HKDF_SHA256,
        sym: HpkeSymmetricCipherSuite {
            kdf_id: HpkeKdf::HKDF_SHA256,
            aead_id: HpkeAead::AES_128_GCM,
        },
    },
    agreement: &agreement::ECDH_P256,
    aead: &aead::AES_128_GCM,
};

pub(crate) static DHKEM_P256_HKDF_SHA256_AES_256: &HpkeRing<32> = &HpkeRing {
    suite: HpkeSuite {
        kem: HpkeKem::DHKEM_P256_HKDF_SHA256,
        sym: HpkeSymmetricCipherSuite {
            kdf_id: HpkeKdf::HKDF_SHA256,
            aead_id: HpkeAead::AES_256_GCM,
        },
    },
    agreement: &agreement::ECDH_P256,
    aead: &aead::AES_256_GCM,
};

pub(crate) static DHKEM_P256_HKDF_SHA256_CHACHA20_POLY1305: &HpkeRing<32> = &HpkeRing {
    suite: HpkeSuite {
        kem: HpkeKem::DHKEM_P256_HKDF_SHA256,
        sym: HpkeSymmetricCipherSuite {
            kdf_id: HpkeKdf::HKDF_SHA256,
            aead_id: HpkeAead::CHACHA20_POLY_1305,
        },
    },
    agreement: &agreement::ECDH_P256,
    aead: &aead::CHACHA20_POLY1305,
};

/// Parses an RFC 9849 `ECHConfigList` wire payload into `EchMode::Enable`.
pub(crate) fn ech_mode_from_config_list(ech_config_list: &[u8]) -> Result<EchMode, Error> {
    let config = EchConfig::new(
        EchConfigListBytes::from(ech_config_list),
        ALL_SUPPORTED_SUITES,
    )?;
    Ok(EchMode::Enable(config))
}

/// Builds an anti-ossification `EchMode::Grease` configuration.
///
/// `rustls` 0.23 encodes GREASE ClientHello extensions with
/// `HpkeKem::DHKEM_P256_HKDF_SHA256`, so the suite and ephemeral placeholder
/// public key must both be P-256.
pub(crate) fn grease_ech_mode() -> Result<EchMode, Error> {
    let rng = SystemRandom::new();
    let private_key = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| Error::General("failed to generate ECH GREASE key".into()))?;
    let public_key = private_key
        .compute_public_key()
        .map_err(|_| Error::General("failed to compute ECH GREASE public key".into()))?;
    Ok(EchMode::Grease(EchGreaseConfig::new(
        DHKEM_P256_HKDF_SHA256_AES_128,
        HpkePublicKey(public_key.as_ref().to_vec()),
    )))
}

/// Builds a `rustls::ClientConfig` using `ring`, the given root store, HTTP/1.1
/// ALPN, and the requested ECH mode (TLS 1.3 is selected automatically by
/// `with_ech`).
pub(crate) fn tls_config_with_ech(
    mode: EchMode,
    roots: rustls::RootCertStore,
) -> Result<rustls::ClientConfig, Error> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_ech(mode)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Builds a standard WebPKI `rustls::ClientConfig` (TLS 1.3 / 1.2) with
/// HTTP/1.1 ALPN for non-ECH connections such as the out-of-band relay tunnel.
pub(crate) fn tls_config_standard(
    roots: rustls::RootCertStore,
) -> Result<rustls::ClientConfig, Error> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Extracts re-encoded `ECHConfigList` bytes if `err` is an RFC 9849
/// `ech_required` rejection carrying non-empty `retry_configs`.
pub(crate) fn extract_ech_retry_configs(err: &std::io::Error) -> Option<Vec<u8>> {
    let tls_err = err.get_ref()?.downcast_ref::<Error>()?;
    match tls_err {
        Error::PeerIncompatible(PeerIncompatible::ServerRejectedEncryptedClientHello(Some(
            configs,
        ))) if !configs.is_empty() => {
            let mut encoded = Vec::new();
            configs.encode(&mut encoded);
            Some(encoded)
        }
        _ => None,
    }
}

/// Returns `true` when `err` represents a peer certificate validation failure
/// that must never be bypassed by downgrading TLS verification.
pub(crate) fn is_certificate_error(err: &std::io::Error) -> bool {
    err.get_ref()
        .and_then(|inner| inner.downcast_ref::<Error>())
        .is_some_and(|tls_err| matches!(tls_err, Error::InvalidCertificate(_)))
}

pub(crate) struct HpkeRing<const KEY_SIZE: usize> {
    suite: HpkeSuite,
    agreement: &'static agreement::Algorithm,
    aead: &'static aead::Algorithm,
}

impl<const KEY_SIZE: usize> Debug for HpkeRing<KEY_SIZE> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.suite.fmt(f)
    }
}

impl<const KEY_SIZE: usize> Hpke for HpkeRing<KEY_SIZE> {
    fn seal(
        &self,
        info: &[u8],
        aad: &[u8],
        plaintext: &[u8],
        pub_key: &HpkePublicKey,
    ) -> Result<(EncapsulatedSecret, Vec<u8>), Error> {
        let (enc, mut sealer) = self.setup_sealer(info, pub_key)?;
        Ok((enc, sealer.seal(aad, plaintext)?))
    }

    fn setup_sealer(
        &self,
        info: &[u8],
        pub_key: &HpkePublicKey,
    ) -> Result<(EncapsulatedSecret, Box<dyn HpkeSealer + 'static>), Error> {
        let rng = SystemRandom::new();
        let sk_e = agreement::EphemeralPrivateKey::generate(self.agreement, &rng)
            .map_err(|_| Error::General("HPKE ephemeral key generation failed".into()))?;
        let enc_bytes = sk_e
            .compute_public_key()
            .map_err(|_| Error::General("HPKE ephemeral public key failed".into()))?
            .as_ref()
            .to_vec();
        let peer = agreement::UnparsedPublicKey::new(self.agreement, &pub_key.0);
        let kem_suite = kem_suite_id(self.suite.kem);
        let mut kem_context = Vec::with_capacity(enc_bytes.len() + pub_key.0.len());
        kem_context.extend_from_slice(&enc_bytes);
        kem_context.extend_from_slice(&pub_key.0);

        let shared_secret = agreement::agree_ephemeral(sk_e, &peer, |dh| {
            let eae_prk = labeled_extract(&kem_suite, None, b"eae_prk", dh);
            labeled_expand::<SHA256_LEN>(&kem_suite, &eae_prk, b"shared_secret", &kem_context)
        })
        .map_err(|_| Error::General("HPKE key agreement failed".into()))?;

        let schedule = key_schedule_base::<KEY_SIZE>(self.suite, self.aead, &shared_secret, info);
        let mut ss_wipe = shared_secret;
        ss_wipe.zeroize();
        Ok((EncapsulatedSecret(enc_bytes), Box::new(schedule)))
    }

    fn open(
        &self,
        _enc: &EncapsulatedSecret,
        _info: &[u8],
        _aad: &[u8],
        _ciphertext: &[u8],
        _secret_key: &HpkePrivateKey,
    ) -> Result<Vec<u8>, Error> {
        Err(Error::General(
            "ring HPKE opener is not supported in the client".into(),
        ))
    }

    fn setup_opener(
        &self,
        _enc: &EncapsulatedSecret,
        _info: &[u8],
        _secret_key: &HpkePrivateKey,
    ) -> Result<Box<dyn HpkeOpener + 'static>, Error> {
        Err(Error::General(
            "ring HPKE opener is not supported in the client".into(),
        ))
    }

    fn generate_key_pair(&self) -> Result<(HpkePublicKey, HpkePrivateKey), Error> {
        Err(Error::General(
            "ring HPKE raw private-key export is not supported in the client".into(),
        ))
    }

    fn suite(&self) -> HpkeSuite {
        self.suite
    }
}

struct KeySchedule<const KEY_SIZE: usize> {
    aead: &'static aead::Algorithm,
    key: [u8; KEY_SIZE],
    base_nonce: [u8; NONCE_LEN],
    seq: u32,
}

impl<const KEY_SIZE: usize> Drop for KeySchedule<KEY_SIZE> {
    fn drop(&mut self) {
        self.key.zeroize();
        self.base_nonce.zeroize();
    }
}

impl<const KEY_SIZE: usize> Debug for KeySchedule<KEY_SIZE> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingHpkeSealer").finish()
    }
}

impl<const KEY_SIZE: usize> KeySchedule<KEY_SIZE> {
    fn compute_nonce(&self) -> Nonce {
        let mut nonce = [0u8; NONCE_LEN];
        let seq_bytes = self.seq.to_be_bytes();
        nonce[NONCE_LEN - seq_bytes.len()..].copy_from_slice(&seq_bytes);
        for (dst, &base) in nonce.iter_mut().zip(&self.base_nonce) {
            *dst ^= base;
        }
        Nonce::assume_unique_for_key(nonce)
    }
}

impl<const KEY_SIZE: usize> HpkeSealer for KeySchedule<KEY_SIZE> {
    fn seal(&mut self, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, Error> {
        if self.seq == u32::MAX {
            return Err(Error::General("HPKE sequence limit reached".into()));
        }
        let unbound = UnboundKey::new(self.aead, &self.key)
            .map_err(|_| Error::General("HPKE AEAD key init failed".into()))?;
        let key = LessSafeKey::new(unbound);
        let nonce = self.compute_nonce();
        self.seq += 1;
        let mut buf = Vec::from(plaintext);
        key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut buf)
            .map_err(|_| Error::General("HPKE AEAD seal failed".into()))?;
        Ok(buf)
    }
}

struct ExactLen(usize);

impl hkdf::KeyType for ExactLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn kem_suite_id(kem: HpkeKem) -> [u8; 5] {
    let id = u16::from(kem).to_be_bytes();
    [b'K', b'E', b'M', id[0], id[1]]
}

fn hpke_suite_id(suite: HpkeSuite) -> [u8; 10] {
    let kem = u16::from(suite.kem).to_be_bytes();
    let kdf = u16::from(suite.sym.kdf_id).to_be_bytes();
    let aead = u16::from(suite.sym.aead_id).to_be_bytes();
    [
        b'H', b'P', b'K', b'E', kem[0], kem[1], kdf[0], kdf[1], aead[0], aead[1],
    ]
}

fn labeled_extract(suite_id: &[u8], salt: Option<&[u8]>, label: &[u8], ikm: &[u8]) -> hkdf::Prk {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, salt.unwrap_or(&[]));
    let mut labeled =
        Vec::with_capacity(HPKE_VERSION_LABEL.len() + suite_id.len() + label.len() + ikm.len());
    labeled.extend_from_slice(HPKE_VERSION_LABEL);
    labeled.extend_from_slice(suite_id);
    labeled.extend_from_slice(label);
    labeled.extend_from_slice(ikm);
    let prk = salt.extract(&labeled);
    labeled.zeroize();
    prk
}

fn labeled_expand<const L: usize>(
    suite_id: &[u8],
    prk: &hkdf::Prk,
    label: &[u8],
    info: &[u8],
) -> [u8; L] {
    let len_be = (L as u16).to_be_bytes();
    let info_slices = [len_be.as_slice(), HPKE_VERSION_LABEL, suite_id, label, info];
    let mut out = [0u8; L];
    let okm = prk
        .expand(&info_slices, ExactLen(L))
        .expect("HPKE L fits within SHA-256 HKDF-Expand limit");
    okm.fill(&mut out)
        .expect("HPKE output buffer matches ExactLen");
    out
}

fn extract_prk_bytes(suite_id: &[u8], label: &[u8], ikm: &[u8]) -> [u8; SHA256_LEN] {
    // Ring's Prk does not expose raw bytes directly; derive directly with HMAC-SHA256
    // (RFC 5869: HKDF-Extract(salt="", IKM) == HMAC-SHA256(key=zeros, msg=IKM)).
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[0u8; SHA256_LEN]);
    let mut ctx = ring::hmac::Context::with_key(&key);
    ctx.update(HPKE_VERSION_LABEL);
    ctx.update(suite_id);
    ctx.update(label);
    ctx.update(ikm);
    let tag = ctx.sign();
    let mut out = [0u8; SHA256_LEN];
    out.copy_from_slice(tag.as_ref());
    out
}

fn key_schedule_base<const KEY_SIZE: usize>(
    suite: HpkeSuite,
    aead: &'static aead::Algorithm,
    shared_secret: &[u8],
    info: &[u8],
) -> KeySchedule<KEY_SIZE> {
    let suite_id = hpke_suite_id(suite);
    let psk_id_hash = extract_prk_bytes(&suite_id, b"psk_id_hash", &[]);
    let info_hash = extract_prk_bytes(&suite_id, b"info_hash", info);
    let mut context = [0u8; 1 + SHA256_LEN + SHA256_LEN];
    context[0] = MODE_BASE;
    context[1..1 + SHA256_LEN].copy_from_slice(&psk_id_hash);
    context[1 + SHA256_LEN..].copy_from_slice(&info_hash);

    let secret = labeled_extract(&suite_id, Some(shared_secret), b"secret", &[]);
    let key = labeled_expand::<KEY_SIZE>(&suite_id, &secret, b"key", &context);
    let base_nonce = labeled_expand::<NONCE_LEN>(&suite_id, &secret, b"base_nonce", &context);
    KeySchedule {
        aead,
        key,
        base_nonce,
        seq: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn rfc9180_a11_x25519_aes128_gcm_key_schedule_and_seal_match_vector() {
        // RFC 9180 Appendix A.1.1 (DHKEM(X25519, HKDF-SHA256), HKDF-SHA256, AES-128-GCM).
        let shared_secret =
            unhex("fe0e18c9f024ce43799ae393c7e8fe8fce9d218875e8227b0187c04e7d2ea1fc");
        let info = unhex("4f6465206f6e2061204772656369616e2055726e");
        let aad = unhex("436f756e742d30");
        let pt = unhex("4265617574792069732074727574682c20747275746820626561757479");
        let expected_key = unhex("4531685d41d65f03dc48f6b8302c05b0");
        let expected_nonce = unhex("56d890e5accaaf011cff4b7d");
        let expected_ct = unhex("f938558b5d72f1a23810b4be2ab4f84331acc02fc97babc53a52ae8218a355a96d8770ac83d07bea87e13c512a");

        let mut schedule = key_schedule_base::<16>(
            DHKEM_X25519_HKDF_SHA256_AES_128.suite,
            &aead::AES_128_GCM,
            &shared_secret,
            &info,
        );
        assert_eq!(schedule.key.as_slice(), expected_key.as_slice());
        assert_eq!(schedule.base_nonce.as_slice(), expected_nonce.as_slice());
        let ct = schedule.seal(&aad, &pt).unwrap();
        assert_eq!(ct, expected_ct);
    }

    #[test]
    fn grease_ech_config_and_tls_builder_succeed_without_aws_lc() {
        let mode = grease_ech_mode().unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = tls_config_with_ech(mode, roots).unwrap();
        assert_eq!(cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn ech_mode_parses_valid_config_list_and_rejects_corrupt_bytes() {
        // Minimal valid ECHConfigList (v18, config_id=1, DHKEM_X25519, HKDF_SHA256, AES_128_GCM).
        let mut config = Vec::new();
        config.extend_from_slice(&0xfe0du16.to_be_bytes()); // version Draft-18 / RFC 9849
        let mut contents = Vec::new();
        contents.push(1); // config_id
        contents.extend_from_slice(&0x0020u16.to_be_bytes()); // X25519
        contents.extend_from_slice(&32u16.to_be_bytes()); // pub key len
        contents.extend_from_slice(&[7u8; 32]); // pub key
        contents.extend_from_slice(&4u16.to_be_bytes()); // cipher suites len (1 suite)
        contents.extend_from_slice(&0x0001u16.to_be_bytes()); // HKDF-SHA256
        contents.extend_from_slice(&0x0001u16.to_be_bytes()); // AES-128-GCM
        contents.push(32); // maximum_name_length
        let public_name = b"public.example.test";
        contents.push(public_name.len() as u8);
        contents.extend_from_slice(public_name);
        contents.extend_from_slice(&0u16.to_be_bytes()); // extensions len
        config.extend_from_slice(&(contents.len() as u16).to_be_bytes());
        config.extend_from_slice(&contents);
        let mut list = Vec::new();
        list.extend_from_slice(&(config.len() as u16).to_be_bytes());
        list.extend_from_slice(&config);

        assert!(matches!(
            ech_mode_from_config_list(&list),
            Ok(EchMode::Enable(_))
        ));
        assert!(ech_mode_from_config_list(b"not-an-ech-list").is_err());
    }
}
