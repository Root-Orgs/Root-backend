//! Request signing.
//!
//! Every notification carries:
//!
//! ```text
//! Root-Signature: t=1797369868,v1=9f86d081884c7d65...
//! ```
//!
//! where `v1` is `HMAC-SHA256(secret, "<t>.<raw body>")`.
//!
//! Two details matter and are easy to get wrong:
//!
//! - **The timestamp is inside the MAC.** Signing only the body lets anyone
//!   who captures one delivery replay it forever; the receiver has no way to
//!   tell a replay from a fresh event. Binding `t` into the signed string and
//!   rejecting old timestamps closes that.
//! - **Comparison must be constant-time.** A byte-by-byte `==` on a MAC leaks
//!   how many leading bytes matched, which is enough to forge one byte at a
//!   time. [`verify`] uses a constant-time compare, and is exported so
//!   merchants can copy it rather than inventing their own.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

/// Header carrying the signature.
pub const SIGNATURE_HEADER: &str = "Root-Signature";

/// How much clock skew a receiver should tolerate, in seconds.
pub const DEFAULT_TOLERANCE_SECS: i64 = 300;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SignatureError {
    #[error("signature header is malformed")]
    Malformed,

    #[error("signature does not match")]
    Mismatch,

    #[error("timestamp is outside the accepted window")]
    StaleTimestamp,
}

/// Compute the `Root-Signature` header value for a body at a given time.
pub fn sign(secret: &str, timestamp: i64, body: &str) -> String {
    format!("t={timestamp},v1={}", mac_hex(secret, timestamp, body))
}

fn mac_hex(secret: &str, timestamp: i64, body: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(format!("{timestamp}.{body}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Verify a `Root-Signature` header against a body.
///
/// This is the function a merchant should run on their side; it is public so
/// the documented integration is the same code we test.
pub fn verify(
    secret: &str,
    header: &str,
    body: &str,
    now: i64,
    tolerance_secs: i64,
) -> Result<(), SignatureError> {
    let (mut timestamp, mut provided) = (None, None);

    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => timestamp = v.parse::<i64>().ok(),
            Some(("v1", v)) => provided = Some(v.trim().to_owned()),
            _ => {}
        }
    }

    let (timestamp, provided) = match (timestamp, provided) {
        (Some(t), Some(p)) if !p.is_empty() => (t, p),
        _ => return Err(SignatureError::Malformed),
    };

    // Reject replays before spending time on the MAC.
    if (now - timestamp).abs() > tolerance_secs {
        return Err(SignatureError::StaleTimestamp);
    }

    let expected = mac_hex(secret, timestamp, body);

    // Constant-time: a short-circuiting compare leaks the matching prefix
    // length, which is enough to forge a signature byte by byte.
    if expected.as_bytes().ct_eq(provided.as_bytes()).into() {
        Ok(())
    } else {
        Err(SignatureError::Mismatch)
    }
}

/// Generate a webhook signing secret.
pub fn generate_secret() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("whsec_{}", hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "whsec_test";
    const BODY: &str = r#"{"event":"deposit.confirmed","amount":"60000000"}"#;
    const NOW: i64 = 1_797_369_868;

    #[test]
    fn a_signature_verifies_against_its_own_body() {
        let header = sign(SECRET, NOW, BODY);
        assert!(verify(SECRET, &header, BODY, NOW, DEFAULT_TOLERANCE_SECS).is_ok());
    }

    #[test]
    fn signing_is_deterministic() {
        assert_eq!(sign(SECRET, NOW, BODY), sign(SECRET, NOW, BODY));
    }

    #[test]
    fn a_tampered_body_fails() {
        let header = sign(SECRET, NOW, BODY);
        let tampered = r#"{"event":"deposit.confirmed","amount":"99999999"}"#;

        assert_eq!(
            verify(SECRET, &header, tampered, NOW, DEFAULT_TOLERANCE_SECS),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn the_wrong_secret_fails() {
        let header = sign(SECRET, NOW, BODY);
        assert_eq!(
            verify("whsec_other", &header, BODY, NOW, DEFAULT_TOLERANCE_SECS),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn a_replayed_delivery_is_rejected_once_it_is_stale() {
        let header = sign(SECRET, NOW, BODY);

        // Same bytes, captured and replayed an hour later.
        assert_eq!(
            verify(SECRET, &header, BODY, NOW + 3_600, DEFAULT_TOLERANCE_SECS),
            Err(SignatureError::StaleTimestamp)
        );
        // Still fine inside the window.
        assert!(verify(SECRET, &header, BODY, NOW + 60, DEFAULT_TOLERANCE_SECS).is_ok());
    }

    #[test]
    fn a_timestamp_from_the_future_is_also_rejected() {
        // Guards against a receiver whose clock has run backwards.
        let header = sign(SECRET, NOW + 3_600, BODY);
        assert_eq!(
            verify(SECRET, &header, BODY, NOW, DEFAULT_TOLERANCE_SECS),
            Err(SignatureError::StaleTimestamp)
        );
    }

    #[test]
    fn moving_the_timestamp_invalidates_the_signature() {
        // The timestamp is inside the MAC, so an attacker cannot refresh a
        // captured delivery by editing `t` to defeat the staleness check.
        let header = sign(SECRET, NOW, BODY);
        let v1 = header.split("v1=").nth(1).unwrap();
        let forged = format!("t={},v1={v1}", NOW + 3_600);

        assert_eq!(
            verify(SECRET, &forged, BODY, NOW + 3_600, DEFAULT_TOLERANCE_SECS),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn malformed_headers_are_refused() {
        for bad in ["", "garbage", "t=123", "v1=abc", "t=notanumber,v1=abc", "t=123,v1="] {
            assert_eq!(
                verify(SECRET, bad, BODY, NOW, DEFAULT_TOLERANCE_SECS),
                Err(SignatureError::Malformed),
                "{bad}"
            );
        }
    }

    #[test]
    fn secrets_are_unique_and_prefixed() {
        let a = generate_secret();
        let b = generate_secret();

        assert_ne!(a, b);
        assert!(a.starts_with("whsec_"));
        assert_eq!(a.len(), "whsec_".len() + 64);
    }
}
