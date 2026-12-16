//! Signed outbound deposit notifications.

pub mod sign;

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use sign::{generate_secret, sign, verify, SignatureError, SIGNATURE_HEADER};

/// Attempts before a delivery is abandoned.
pub const MAX_ATTEMPTS: i32 = 6;

/// The JSON body a merchant receives.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DepositEvent {
    /// Always `deposit.confirmed` today; present so new event types can be
    /// added without breaking existing receivers.
    pub event: String,
    pub deposit_id: Uuid,
    pub vault_id: Uuid,
    pub customer_id: Option<Uuid>,
    /// The mux id encoded in the deposit address that was paid.
    pub mux_id: Option<u64>,
    /// Stringified: `i128` does not survive a JSON number intact.
    pub amount: String,
    pub asset: String,
    pub token: String,
    pub from: String,
    pub tx_hash: String,
    pub ledger: i32,
    pub closed_at: DateTime<Utc>,
}

impl DepositEvent {
    /// The event name every deposit notification carries.
    pub const CONFIRMED: &'static str = "deposit.confirmed";
}

#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    #[error("transport: {0}")]
    Transport(String),

    #[error("endpoint returned {0}")]
    Status(u16),

    #[error("serialising event: {0}")]
    Encode(#[from] serde_json::Error),
}

/// Result of one delivery attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Attempt {
    Delivered { status: u16 },
    /// Worth trying again — a timeout, a 5xx, or a 429.
    Retry { status: Option<u16>, error: String },
    /// The endpoint rejected it in a way retrying will not fix.
    Permanent { status: u16 },
}

impl Attempt {
    pub fn is_delivered(&self) -> bool {
        matches!(self, Self::Delivered { .. })
    }
}

/// Backoff before attempt number `attempt` (1-based).
///
/// Exponential with a ceiling: a receiver that is down for an hour should not
/// be hammered every five seconds, but a transient blip should clear quickly.
pub fn backoff(attempt: i32) -> Duration {
    let secs = match attempt {
        ..=1 => 5,
        2 => 30,
        3 => 120,
        4 => 600,
        5 => 1_800,
        _ => 3_600,
    };
    Duration::from_secs(secs)
}

#[derive(Clone, Debug)]
pub struct Sender {
    http: reqwest::Client,
}

impl Default for Sender {
    fn default() -> Self {
        Self::new(Duration::from_secs(10))
    }
}

impl Sender {
    pub fn new(timeout: Duration) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(timeout)
                // A merchant endpoint that redirects could be pointed
                // anywhere; deliver only to the URL that was registered.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
        }
    }

    /// Deliver one event.
    pub async fn deliver(
        &self,
        url: &str,
        secret: &str,
        event: &DepositEvent,
    ) -> Result<Attempt, DeliveryError> {
        // Sign the exact bytes that are sent. Re-serialising for the
        // signature would risk a different key order than the body, and the
        // receiver's check would fail for no visible reason.
        let body = serde_json::to_string(event)?;
        let timestamp = Utc::now().timestamp();
        let signature = sign(secret, timestamp, &body);

        let response = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .header(SIGNATURE_HEADER, signature)
            .header("Root-Event", &event.event)
            .body(body)
            .send()
            .await;

        Ok(match response {
            Ok(resp) => {
                let status = resp.status().as_u16();
                match status {
                    200..=299 => Attempt::Delivered { status },
                    // Retry on rate limiting and server-side failures only.
                    429 | 500..=599 => Attempt::Retry {
                        status: Some(status),
                        error: format!("endpoint returned {status}"),
                    },
                    _ => Attempt::Permanent { status },
                }
            }
            Err(err) => Attempt::Retry {
                status: None,
                error: err.to_string(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(mux_id: Option<u64>, amount: i128) -> DepositEvent {
        DepositEvent {
            event: DepositEvent::CONFIRMED.to_owned(),
            deposit_id: Uuid::new_v4(),
            vault_id: Uuid::new_v4(),
            customer_id: mux_id.map(|_| Uuid::new_v4()),
            mux_id,
            amount: amount.to_string(),
            asset: "native".to_owned(),
            token: "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC".to_owned(),
            from: "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG".to_owned(),
            tx_hash: "8edf3304c329aaf5dfce2dfd3280eecde4cda8fbaca2e4954e5316882a9eb54b".to_owned(),
            ledger: 6_279_522,
            closed_at: Utc::now(),
        }
    }

    #[test]
    fn backoff_grows_then_plateaus() {
        let steps: Vec<u64> = (1..=7).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(steps, vec![5, 30, 120, 600, 1_800, 3_600, 3_600]);

        // Monotonic: a later attempt never waits less than an earlier one.
        assert!(steps.windows(2).all(|w| w[1] >= w[0]));
    }

    #[test]
    fn backoff_handles_nonsense_attempt_numbers() {
        assert_eq!(backoff(0).as_secs(), 5);
        assert_eq!(backoff(-5).as_secs(), 5);
    }

    #[test]
    fn the_event_body_round_trips() {
        let event = sample(Some(1), 60_000_000);

        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<DepositEvent>(&json).unwrap(), event);
        // Amount must be a JSON string, not a number.
        assert!(json.contains(r#""amount":"60000000""#));
    }

    #[test]
    fn huge_amounts_survive_the_json_round_trip() {
        let event = sample(None, i128::MAX);
        let back: DepositEvent =
            serde_json::from_str(&serde_json::to_string(&event).unwrap()).unwrap();

        assert_eq!(back.amount, i128::MAX.to_string());
    }

    #[test]
    fn the_signature_covers_the_exact_bytes_sent() {
        let event = sample(Some(7), 1);

        let body = serde_json::to_string(&event).unwrap();
        let header = sign("whsec_x", 1_797_369_868, &body);

        assert!(verify("whsec_x", &header, &body, 1_797_369_868, 300).is_ok());
    }
}
