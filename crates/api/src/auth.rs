//! Merchant authentication.
//!
//! Passwords are hashed with Argon2id and a per-password random salt. Sessions
//! are stateless JWTs signed with a secret supplied at boot.

use argon2::{
    password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
    Argon2,
};
use axum::{
    extract::FromRequestParts,
    http::{header::AUTHORIZATION, request::Parts},
};
use chrono::{Duration, Utc};
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{error::ApiError, AppState};

/// Minimum password length accepted at signup.
pub const MIN_PASSWORD_LEN: usize = 10;

/// How long a session token stays valid.
pub const TOKEN_TTL_HOURS: i64 = 12;

#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    /// Merchant id.
    pub sub: String,
    pub exp: i64,
    pub iat: i64,
}

#[derive(Clone)]
pub struct Keys {
    encoding: EncodingKey,
    decoding: DecodingKey,
}

impl Keys {
    pub fn new(secret: &[u8]) -> Self {
        Self {
            encoding: EncodingKey::from_secret(secret),
            decoding: DecodingKey::from_secret(secret),
        }
    }

    pub fn issue(&self, merchant_id: Uuid) -> Result<String, ApiError> {
        let now = Utc::now();
        let claims = Claims {
            sub: merchant_id.to_string(),
            iat: now.timestamp(),
            exp: (now + Duration::hours(TOKEN_TTL_HOURS)).timestamp(),
        };

        encode(&Header::default(), &claims, &self.encoding)
            .map_err(|e| ApiError::Internal(format!("token encode: {e}")))
    }

    pub fn verify(&self, token: &str) -> Result<Uuid, ApiError> {
        // `Validation` checks `exp` by default; make the algorithm explicit so
        // a token claiming `alg: none` can never be accepted.
        let validation = Validation::new(Algorithm::HS256);

        let data = decode::<Claims>(token, &self.decoding, &validation)
            .map_err(|_| ApiError::Unauthenticated)?;

        data.claims
            .sub
            .parse()
            .map_err(|_| ApiError::Unauthenticated)
    }
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never let signing material reach a log line.
        f.write_str("Keys(<redacted>)")
    }
}

pub fn hash_password(password: &str) -> Result<String, ApiError> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| ApiError::Internal(format!("hash: {e}")))
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|parsed| {
            Argon2::default()
                .verify_password(password.as_bytes(), &parsed)
                .is_ok()
        })
        .unwrap_or(false)
}

/// Prefix identifying an API key rather than a dashboard JWT.
pub const API_KEY_PREFIX: &str = "rk_";

/// How the caller proved who they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Credential {
    /// A human, signed into the dashboard. Full access to their own data.
    Dashboard,
    /// A machine. Carries a scope, and may be pinned to a single vault.
    ApiKey {
        scope: root_store::Scope,
        vault_id: Option<Uuid>,
    },
}

/// An authenticated merchant.
///
/// One extractor handles both credential types so no handler can accidentally
/// accept only one of them — and so adding a route cannot accidentally leave
/// API keys unauthorised or, worse, unchecked.
#[derive(Clone, Copy, Debug)]
pub struct Merchant(pub Uuid, pub Credential);

impl Merchant {
    pub fn id(&self) -> Uuid {
        self.0
    }

    /// Reject a read-only key on a mutating route.
    pub fn require_write(&self) -> Result<(), ApiError> {
        match self.1 {
            Credential::Dashboard => Ok(()),
            Credential::ApiKey { scope, .. } if scope.allows_write() => Ok(()),
            Credential::ApiKey { .. } => Err(ApiError::Forbidden(
                "this API key is read-only".into(),
            )),
        }
    }

    /// Reject a vault-scoped key reaching a vault it was not issued for.
    ///
    /// Checked in addition to merchant ownership, never instead of it.
    pub fn require_vault(&self, vault_id: Uuid) -> Result<(), ApiError> {
        match self.1 {
            Credential::ApiKey {
                vault_id: Some(allowed),
                ..
            } if allowed != vault_id => Err(ApiError::Forbidden(
                "this API key is scoped to a different vault".into(),
            )),
            _ => Ok(()),
        }
    }
}

impl FromRequestParts<AppState> for Merchant {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let presented = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or(ApiError::Unauthenticated)?;

        if presented.starts_with(API_KEY_PREFIX) {
            let resolved = state
                .store
                .resolve_api_key(presented)
                .await?
                .ok_or(ApiError::Unauthenticated)?;

            return Ok(Merchant(
                resolved.merchant_id,
                Credential::ApiKey {
                    scope: resolved.scope,
                    vault_id: resolved.vault_id,
                },
            ));
        }

        Ok(Merchant(
            state.keys.verify(presented)?,
            Credential::Dashboard,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_verifies_against_its_own_hash() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("wrong password", &hash));
    }

    #[test]
    fn the_same_password_hashes_differently_every_time() {
        // Per-password salt: identical passwords must not share a hash, or
        // one leaked hash reveals every account using that password.
        let a = hash_password("same password").unwrap();
        let b = hash_password("same password").unwrap();
        assert_ne!(a, b);
        assert!(verify_password("same password", &a));
        assert!(verify_password("same password", &b));
    }

    #[test]
    fn a_malformed_hash_never_verifies() {
        for junk in ["", "not-a-hash", "$argon2id$v=19$garbage"] {
            assert!(!verify_password("anything", junk), "{junk}");
        }
    }

    #[test]
    fn a_token_round_trips_to_its_merchant() {
        let keys = Keys::new(b"test-secret-value");
        let id = Uuid::new_v4();
        assert_eq!(keys.verify(&keys.issue(id).unwrap()).unwrap(), id);
    }

    #[test]
    fn a_token_signed_with_another_secret_is_rejected() {
        let mine = Keys::new(b"my-secret");
        let theirs = Keys::new(b"their-secret");
        let forged = theirs.issue(Uuid::new_v4()).unwrap();

        assert!(mine.verify(&forged).is_err());
    }

    #[test]
    fn junk_tokens_are_rejected() {
        let keys = Keys::new(b"secret");
        for junk in ["", "abc", "a.b.c", "Bearer x"] {
            assert!(keys.verify(junk).is_err(), "{junk}");
        }
    }

    #[test]
    fn an_unsigned_token_is_rejected() {
        // `alg: none` is the classic JWT bypass; HS256 is pinned so a token
        // asserting no signature cannot be accepted.
        let keys = Keys::new(b"secret");
        let claims = Claims {
            sub: Uuid::new_v4().to_string(),
            iat: Utc::now().timestamp(),
            exp: (Utc::now() + Duration::hours(1)).timestamp(),
        };
        let unsigned = format!(
            "{}.{}.",
            b64(r#"{"alg":"none","typ":"JWT"}"#),
            b64(&serde_json::to_string(&claims).unwrap())
        );

        assert!(keys.verify(&unsigned).is_err());
    }

    #[test]
    fn an_expired_token_is_rejected() {
        let keys = Keys::new(b"secret");
        let claims = Claims {
            sub: Uuid::new_v4().to_string(),
            iat: (Utc::now() - Duration::hours(24)).timestamp(),
            exp: (Utc::now() - Duration::hours(1)).timestamp(),
        };
        let expired = encode(
            &Header::default(),
            &claims,
            &EncodingKey::from_secret(b"secret"),
        )
        .unwrap();

        assert!(keys.verify(&expired).is_err());
    }

    #[test]
    fn keys_do_not_print_their_secret() {
        let rendered = format!("{:?}", Keys::new(b"super-secret-signing-key"));
        assert!(!rendered.contains("super-secret"));
    }

    fn b64(s: &str) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        URL_SAFE_NO_PAD.encode(s.as_bytes())
    }
}
