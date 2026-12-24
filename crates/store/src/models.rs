//! Row types.
//!
//! `mux_id` and `amount` live in `numeric` columns and are selected as text,
//! because `u64` and `i128` have no native Postgres integer type wide enough.
//! Every query that returns them must cast: `mux_id::text`, `amount::text`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgRow, Row};
use uuid::Uuid;

use crate::StoreError;

type Result<T> = std::result::Result<T, StoreError>;

pub fn parse_u64(value: String, column: &'static str) -> Result<u64> {
    value
        .parse()
        .map_err(|_| StoreError::NumericOutOfRange { column, value })
}

pub fn parse_i128(value: String, column: &'static str) -> Result<i128> {
    value
        .parse()
        .map_err(|_| StoreError::NumericOutOfRange { column, value })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Merchant {
    pub id: Uuid,
    pub email: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Vault {
    pub id: Uuid,
    pub merchant_id: Uuid,
    /// The single `C...` address every customer of this merchant pays into.
    pub contract_address: String,
    pub network: String,
    pub label: Option<String>,
    pub start_ledger: i32,
    pub created_at: DateTime<Utc>,
}

impl Vault {
    pub(crate) fn from_row(row: &PgRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            merchant_id: row.try_get("merchant_id")?,
            contract_address: row.try_get("contract_address")?,
            network: row.try_get("network")?,
            label: row.try_get("label")?,
            start_ledger: row.try_get("start_ledger")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Customer {
    pub id: Uuid,
    pub vault_id: Uuid,
    /// The 64-bit id encoded into this customer's deposit address.
    pub mux_id: u64,
    /// The merchant's own identifier for this customer.
    pub reference: Option<String>,
    /// The `W...` address handed out.
    pub deposit_address: String,
    pub created_at: DateTime<Utc>,
}

impl Customer {
    pub(crate) fn from_row(row: &PgRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            vault_id: row.try_get("vault_id")?,
            mux_id: parse_u64(row.try_get("mux_id")?, "mux_id")?,
            reference: row.try_get("reference")?,
            deposit_address: row.try_get("deposit_address")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Deposit {
    pub id: Uuid,
    pub vault_id: Uuid,
    /// `None` when the payment could not be attributed to a known customer.
    pub customer_id: Option<Uuid>,
    /// What the chain reported, whether or not we issued that id.
    pub mux_id: Option<u64>,
    /// RPC event id — unique, and the reason a replayed cursor is harmless.
    pub event_cursor: String,
    pub tx_hash: String,
    pub ledger: i32,
    pub closed_at: DateTime<Utc>,
    pub token: String,
    pub asset: String,
    /// Serialised as a string: `i128` exceeds what JSON numbers hold safely.
    #[serde(with = "i128_as_string")]
    pub amount: i128,
    pub from_address: String,
}

impl Deposit {
    pub(crate) fn from_row(row: &PgRow) -> Result<Self> {
        let mux_id: Option<String> = row.try_get("mux_id")?;

        Ok(Self {
            id: row.try_get("id")?,
            vault_id: row.try_get("vault_id")?,
            customer_id: row.try_get("customer_id")?,
            mux_id: mux_id.map(|v| parse_u64(v, "mux_id")).transpose()?,
            event_cursor: row.try_get("event_cursor")?,
            tx_hash: row.try_get("tx_hash")?,
            ledger: row.try_get("ledger")?,
            closed_at: row.try_get("closed_at")?,
            token: row.try_get("token")?,
            asset: row.try_get("asset")?,
            amount: parse_i128(row.try_get("amount")?, "amount")?,
            from_address: row.try_get("from_address")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Withdrawal {
    pub id: Uuid,
    pub vault_id: Uuid,
    pub event_cursor: String,
    pub tx_hash: String,
    pub ledger: i32,
    pub closed_at: DateTime<Utc>,
    pub token: String,
    pub asset: String,
    #[serde(with = "i128_as_string")]
    pub amount: i128,
    pub to_address: String,
}

impl Withdrawal {
    pub(crate) fn from_row(row: &PgRow) -> Result<Self> {
        Ok(Self {
            id: row.try_get("id")?,
            vault_id: row.try_get("vault_id")?,
            event_cursor: row.try_get("event_cursor")?,
            tx_hash: row.try_get("tx_hash")?,
            ledger: row.try_get("ledger")?,
            closed_at: row.try_get("closed_at")?,
            token: row.try_get("token")?,
            asset: row.try_get("asset")?,
            amount: parse_i128(row.try_get("amount")?, "amount")?,
            to_address: row.try_get("to_address")?,
        })
    }
}

/// `i128` round-trips as a decimal string.
///
/// A JSON number loses precision above 2^53, which for 7-decimal Stellar
/// amounts starts to bite around 900 million units — well inside the range a
/// stablecoin treasury reaches.
mod i128_as_string {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &i128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i128, D::Error> {
        let raw = String::deserialize(d)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}
