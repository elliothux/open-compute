//! Ed25519 signature verification for the signed template catalog.

use base64::Engine as _;
use open_compute_core::{ErrorCode, PlatformError};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::alg_id;

/// Embedded release Ed25519 public key (32 raw bytes, hex-encoded) for `share/templates/catalog.json.sig`.
pub(crate) const EMBEDDED_CATALOG_PUBLIC_KEY_HEX: &str =
    "e421a18764a630a84705442f31f449627478c8d869cc199357752366a56ac01a";

/// Verify a base64-encoded 64-byte raw Ed25519 signature over `payload` using `public_key_bytes`.
pub(crate) fn verify_ed25519_base64(
    public_key_bytes: &[u8; 32],
    payload: &[u8],
    signature_b64: &str,
) -> Result<(), PlatformError> {
    let trimmed = signature_b64.trim();
    let sig_bytes = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|_| signature_invalid("template catalog signature is not valid base64"))?;
    if sig_bytes.len() != 64 {
        return Err(signature_invalid(
            "template catalog Ed25519 signature must be 64 bytes",
        ));
    }
    verify_ed25519_raw(public_key_bytes, payload, &sig_bytes)
}

/// Verify a raw 64-byte Ed25519 signature using `rustls`'s `aws-lc-rs` crypto provider.
pub(crate) fn verify_ed25519_raw(
    public_key_bytes: &[u8; 32],
    payload: &[u8],
    signature_bytes: &[u8],
) -> Result<(), PlatformError> {
    if signature_bytes.len() != 64 {
        return Err(signature_invalid(
            "template catalog Ed25519 signature must be 64 bytes",
        ));
    }
    let provider = aws_lc_rs::default_provider();
    let algorithm = provider
        .signature_verification_algorithms
        .all
        .iter()
        .copied()
        .find(|alg| alg.public_key_alg_id() == alg_id::ED25519)
        .ok_or_else(|| {
            PlatformError::new(
                ErrorCode::PlatformUnavailable,
                "Ed25519 verification algorithm is unavailable in crypto provider",
            )
        })?;
    algorithm
        .verify_signature(public_key_bytes, payload, signature_bytes)
        .map_err(|_| signature_invalid("template catalog Ed25519 signature verification failed"))
}

/// Decode the embedded release Ed25519 public key into 32 raw bytes.
pub(crate) fn embedded_public_key() -> Result<[u8; 32], PlatformError> {
    decode_public_key_hex(EMBEDDED_CATALOG_PUBLIC_KEY_HEX)
}

/// Decode a 64-char hex-encoded Ed25519 public key into 32 raw bytes.
pub(crate) fn decode_public_key_hex(hex_key: &str) -> Result<[u8; 32], PlatformError> {
    let bytes = hex::decode(hex_key.trim())
        .map_err(|_| signature_invalid("invalid Ed25519 public key hex"))?;
    bytes
        .try_into()
        .map_err(|_| signature_invalid("Ed25519 public key must be 32 bytes"))
}

fn signature_invalid(message: &'static str) -> PlatformError {
    PlatformError::new(ErrorCode::ArtifactIntegrityError, message)
}

#[cfg(test)]
pub(crate) mod test_keys {
    use base64::Engine as _;
    use rustls::SignatureScheme;
    use rustls::crypto::aws_lc_rs::sign::any_eddsa_type;
    use rustls::pki_types::PrivatePkcs8KeyDer;

    /// Build a PKCS#8 v1 Ed25519 private key DER from a 32-byte seed and return `(pub_key_32, sign_fn)`.
    pub(crate) fn test_ed25519_keypair(seed: [u8; 32]) -> ([u8; 32], Vec<u8>) {
        // RFC 8410 PKCS#8 v1 prefix for Ed25519 32-byte seed: 16 bytes header + 32 bytes seed = 48 bytes.
        let mut pkcs8 = Vec::with_capacity(48);
        pkcs8.extend_from_slice(&[
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ]);
        pkcs8.extend_from_slice(&seed);
        let signing_key = any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8.clone())).unwrap();
        let spki = signing_key.public_key().unwrap();
        let spki_bytes = spki.as_ref();
        assert_eq!(spki_bytes.len(), 44);
        let pub_key: [u8; 32] = spki_bytes[12..44].try_into().unwrap();
        (pub_key, pkcs8)
    }

    pub(crate) fn sign_ed25519_base64(pkcs8: &[u8], payload: &[u8]) -> String {
        let signing_key = any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8.to_vec())).unwrap();
        let signer = signing_key
            .choose_scheme(&[SignatureScheme::ED25519])
            .unwrap();
        let sig = signer.sign(payload).unwrap();
        base64::engine::general_purpose::STANDARD.encode(sig)
    }
}
