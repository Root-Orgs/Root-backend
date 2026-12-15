//! Parsing SAC `transfer` events as Soroban RPC returns them.
//!
//! The shape is load-bearing and has one trap in it. A transfer to a muxed
//! address carries its data as a **map**:
//!
//! ```jsonc
//! {"map":[{"key":{"symbol":"amount"},     "val":{"i128":"25000000"}},
//!         {"key":{"symbol":"to_muxed_id"},"val":{"u64":"1001"}}]}
//! ```
//!
//! while a transfer to a plain address carries a **bare scalar**:
//!
//! ```jsonc
//! {"i128":"100000000000"}
//! ```
//!
//! Both occur constantly in the same event stream — the second shape covers
//! every ordinary payment on the network *and* a merchant's own withdrawals
//! out of their vault. A parser written against only the map shape will error
//! or silently skip them, which corrupts the balance it is meant to maintain.
//! [`TransferEvent::parse`] handles both.

use serde_json::Value;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("event is not a SAC transfer")]
    NotATransfer,

    #[error("transfer event has {0} topics, expected 4")]
    BadTopicCount(usize),

    #[error("topic {index} ({what}) was missing or not an address/string")]
    BadTopic { index: usize, what: &'static str },

    #[error("event data carried no amount")]
    MissingAmount,

    #[error("amount {0:?} is not a valid i128")]
    BadAmount(String),

    #[error("to_muxed_id {0:?} is not a valid u64")]
    BadMuxedId(String),

    #[error("event is missing required field `{0}`")]
    MissingField(&'static str),
}

/// One SAC `transfer`, flattened into the fields Root cares about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferEvent {
    /// RPC event id — doubles as the durable paging cursor.
    pub cursor: String,
    pub ledger: u32,
    pub closed_at: String,
    pub tx_hash: String,
    /// The token contract that emitted this (the SAC).
    pub token: String,
    pub from: String,
    /// Destination, already de-muxed by the host to its base address.
    pub to: String,
    /// SEP-0011 asset name, e.g. `native` or `USDC:GA5Z…`.
    pub asset: String,
    pub amount: i128,
    /// Present only when the payment was addressed to a muxed address.
    pub to_muxed_id: Option<u64>,
}

impl TransferEvent {
    /// Parse one event object from an RPC `getEvents` response.
    pub fn parse(event: &Value) -> Result<Self, ParseError> {
        let topics = event
            .get("topicJson")
            .and_then(Value::as_array)
            .ok_or(ParseError::MissingField("topicJson"))?;

        if topics.first().and_then(|t| t.get("symbol")).and_then(Value::as_str) != Some("transfer")
        {
            return Err(ParseError::NotATransfer);
        }
        if topics.len() != 4 {
            return Err(ParseError::BadTopicCount(topics.len()));
        }

        let addr = |index: usize, what: &'static str| -> Result<String, ParseError> {
            topics[index]
                .get("address")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(ParseError::BadTopic { index, what })
        };

        let from = addr(1, "from")?;
        let to = addr(2, "to")?;
        let asset = topics[3]
            .get("string")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(ParseError::BadTopic { index: 3, what: "asset" })?;

        let data = event
            .get("valueJson")
            .ok_or(ParseError::MissingField("valueJson"))?;
        let (amount, to_muxed_id) = parse_data(data)?;

        let str_field = |key: &'static str| -> Result<String, ParseError> {
            event
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or(ParseError::MissingField(key))
        };

        Ok(Self {
            cursor: str_field("id")?,
            ledger: event
                .get("ledger")
                .and_then(Value::as_u64)
                .ok_or(ParseError::MissingField("ledger"))? as u32,
            closed_at: str_field("ledgerClosedAt")?,
            tx_hash: str_field("txHash")?,
            token: str_field("contractId")?,
            from,
            to,
            asset,
            amount,
            to_muxed_id,
        })
    }

    /// Parse every transfer in a `getEvents` result, discarding non-transfers.
    ///
    /// Returns the first genuine parse failure: a transfer we *could not*
    /// understand is a bug to surface, never something to skip.
    pub fn parse_batch(events: &[Value]) -> Result<Vec<Self>, ParseError> {
        events
            .iter()
            .filter_map(|e| match Self::parse(e) {
                Err(ParseError::NotATransfer) => None,
                other => Some(other),
            })
            .collect()
    }
}

/// Pull `(amount, to_muxed_id)` out of either data shape.
fn parse_data(data: &Value) -> Result<(i128, Option<u64>), ParseError> {
    // Shape 1: bare scalar — an unmuxed transfer. No attribution rides along.
    if let Some(raw) = data.get("i128").and_then(Value::as_str) {
        return Ok((parse_i128(raw)?, None));
    }

    // Shape 2: map — carries amount and (usually) to_muxed_id.
    let entries = data
        .get("map")
        .and_then(Value::as_array)
        .ok_or(ParseError::MissingAmount)?;

    let mut amount = None;
    let mut muxed_id = None;

    for entry in entries {
        let Some(key) = entry.get("key").and_then(|k| k.get("symbol")).and_then(Value::as_str)
        else {
            continue;
        };
        let val = entry.get("val");

        match key {
            "amount" => {
                let raw = val
                    .and_then(|v| v.get("i128"))
                    .and_then(Value::as_str)
                    .ok_or(ParseError::MissingAmount)?;
                amount = Some(parse_i128(raw)?);
            }
            "to_muxed_id" => {
                // Only the u64 flavour attributes to a customer id. CAP-67
                // also allows string and bytes mux ids; those are not ours,
                // and quietly reading them as a customer would misattribute
                // someone else's money.
                if let Some(raw) = val.and_then(|v| v.get("u64")).and_then(Value::as_str) {
                    muxed_id = Some(
                        raw.parse::<u64>()
                            .map_err(|_| ParseError::BadMuxedId(raw.to_owned()))?,
                    );
                }
            }
            _ => {}
        }
    }

    Ok((amount.ok_or(ParseError::MissingAmount)?, muxed_id))
}

fn parse_i128(raw: &str) -> Result<i128, ParseError> {
    raw.parse::<i128>()
        .map_err(|_| ParseError::BadAmount(raw.to_owned()))
}
