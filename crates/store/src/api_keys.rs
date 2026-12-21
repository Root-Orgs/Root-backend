//! API keys: the credential a fintech's backend actually uses.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

use crate::{Result, Store};

/// Characters of the key kept in clear for display.
const PREFIX_LEN: usize = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// May read balances, deposits, customers.
    Read,
    /// May also issue deposit addresses and register webhooks.
    Write,
}

impl Scope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            _ => None,
        }
    }

    pub fn allows_write(&self) -> bool {
        matches!(self, Self::Write)
    }
}

/// An API key as the dashboard sees it — never the secret.
#[derive(Clone, Debug, Serialize)]
pub struct ApiKey {
    pub id: Uuid,
    pub merchant_id: Uuid,
    /// e.g. `rk_test_a1b2c3`
    pub key_prefix: String,
    pub name: Option<String>,
    pub vault_id: Option<Uuid>,
    pub scope: Scope,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Who a presented key belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedKey {
    pub id: Uuid,
    pub merchant_id: Uuid,
    pub vault_id: Option<Uuid>,
    pub scope: Scope,
}

/// Generate a key. `live` picks the prefix that signals which network it is
/// for, so a test key pasted into production fails loudly instead of quietly
/// pointing at the wrong chain.
pub fn generate_key(live: bool) -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);

    let env = if live { "live" } else { "test" };
    format!("rk_{env}_{}", hex::encode(bytes))
}

pub fn hash_key(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

fn row_to_key(row: &sqlx::postgres::PgRow) -> Result<ApiKey> {
    let scope: String = row.try_get("scope")?;

    Ok(ApiKey {
        id: row.try_get("id")?,
        merchant_id: row.try_get("merchant_id")?,
        key_prefix: row.try_get("key_prefix")?,
        name: row.try_get("name")?,
        vault_id: row.try_get("vault_id")?,
        scope: Scope::parse(&scope).unwrap_or(Scope::Read),
        last_used_at: row.try_get("last_used_at")?,
        revoked_at: row.try_get("revoked_at")?,
        created_at: row.try_get("created_at")?,
    })
}

impl Store {
    /// Store a new key. The caller keeps the secret; we keep only its hash.
    pub async fn create_api_key(
        &self,
        merchant_id: Uuid,
        key: &str,
        name: Option<&str>,
        vault_id: Option<Uuid>,
        scope: Scope,
    ) -> Result<ApiKey> {
        let prefix: String = key.chars().take(PREFIX_LEN).collect();

        let row = sqlx::query(
            "insert into api_keys (merchant_id, key_hash, key_prefix, name, vault_id, scope)
             values ($1, $2, $3, $4, $5, $6)
             returning id, merchant_id, key_prefix, name, vault_id, scope,
                       last_used_at, revoked_at, created_at",
        )
        .bind(merchant_id)
        .bind(hash_key(key))
        .bind(&prefix)
        .bind(name)
        .bind(vault_id)
        .bind(scope.as_str())
        .fetch_one(&self.pool)
        .await?;

        row_to_key(&row)
    }

    pub async fn api_keys_for_merchant(&self, merchant_id: Uuid) -> Result<Vec<ApiKey>> {
        let rows = sqlx::query(
            "select id, merchant_id, key_prefix, name, vault_id, scope,
                    last_used_at, revoked_at, created_at
             from api_keys where merchant_id = $1
             order by revoked_at nulls first, created_at desc",
        )
        .bind(merchant_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(row_to_key).collect()
    }

    /// Resolve a presented key.
    ///
    /// Looks up by hash and records `last_used_at` in the same statement, so
    /// a merchant can see at a glance which keys are live and which are
    /// forgotten — the first thing you want when deciding what to rotate.
    /// Revoked keys never match.
    pub async fn resolve_api_key(&self, key: &str) -> Result<Option<ResolvedKey>> {
        let row = sqlx::query(
            "update api_keys set last_used_at = now()
             where key_hash = $1 and revoked_at is null
             returning id, merchant_id, vault_id, scope",
        )
        .bind(hash_key(key))
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| {
            let scope: String = row.try_get("scope")?;
            Ok(ResolvedKey {
                id: row.try_get("id")?,
                merchant_id: row.try_get("merchant_id")?,
                vault_id: row.try_get("vault_id")?,
                scope: Scope::parse(&scope).unwrap_or(Scope::Read),
            })
        })
        .transpose()
    }

    /// Revoke a key. Scoped by merchant so one tenant cannot revoke another's.
    ///
    /// Rows are kept rather than deleted: after an incident you need to know
    /// a key existed, when it was last used, and when it was killed.
    pub async fn revoke_api_key(&self, merchant_id: Uuid, key_id: Uuid) -> Result<bool> {
        let result = sqlx::query(
            "update api_keys set revoked_at = now()
             where id = $1 and merchant_id = $2 and revoked_at is null",
        )
        .bind(key_id)
        .bind(merchant_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected() > 0)
    }
}
