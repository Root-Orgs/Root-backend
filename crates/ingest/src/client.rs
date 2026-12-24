//! Thin async transport over Soroban RPC, driving the [`Poller`] state machine.

use serde_json::Value;

use crate::{
    rpc::{EventPage, PollError, Poller, Progress},
    Credit, Debit, Movement, TransferEvent, VaultScanner,
};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("transport: {0}")]
    Transport(#[from] reqwest::Error),

    #[error(transparent)]
    Poll(#[from] PollError),

    #[error(transparent)]
    Parse(#[from] crate::ParseError),
}

/// A Soroban RPC endpoint.
#[derive(Clone, Debug)]
pub struct SorobanRpc {
    url: String,
    http: reqwest::Client,
}

impl SorobanRpc {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            http: reqwest::Client::new(),
        }
    }

    async fn post(&self, body: &Value) -> Result<Value, ClientError> {
        Ok(self.http.post(&self.url).json(body).send().await?.json().await?)
    }

    /// Current ledger sequence at the tip.
    ///
    /// Used to pick a sane ingest start: `getEvents` rejects a `startLedger`
    /// outside the retention window, so callers must not guess.
    pub async fn latest_ledger(&self) -> Result<u32, ClientError> {
        let response = self
            .post(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "getLatestLedger"
            }))
            .await?;

        if let Some(err) = response.get("error") {
            return Err(PollError::Rpc(err.to_string()).into());
        }
        response
            .get("result")
            .and_then(|r| r.get("sequence"))
            .and_then(Value::as_u64)
            .map(|s| s as u32)
            .ok_or_else(|| PollError::MissingField("sequence").into())
    }

    /// Fetch one page for the poller's current position.
    pub async fn fetch_page(&self, poller: &Poller) -> Result<EventPage, ClientError> {
        let response = self.post(&poller.next_request()).await?;

        match EventPage::parse(&response) {
            // The parser sees only the response, so it cannot know which
            // ledger was asked for or how wide the gap is. Fill that in here.
            Err(PollError::StartLedgerExpired { oldest_ledger, .. }) => {
                let start_ledger = poller.start_ledger();
                Err(PollError::StartLedgerExpired {
                    start_ledger,
                    oldest_ledger,
                    missed: oldest_ledger.saturating_sub(start_ledger),
                }
                .into())
            }
            other => Ok(other?),
        }
    }

    /// Drain every pending page, returning the credits for one vault.
    ///
    /// Keeps requesting while pages come back full, so a busy ledger range
    /// cannot truncate the result. `max_pages` bounds a single drain so the
    /// caller stays responsive; hitting it is not an error, just "call again".
    pub async fn drain(
        &self,
        poller: &mut Poller,
        scanner: &VaultScanner,
        max_pages: usize,
    ) -> Result<DrainOutcome, ClientError> {
        let mut credits = Vec::new();
        let mut debits = Vec::new();
        let mut pages = 0;

        loop {
            let page = self.fetch_page(poller).await?;
            let transfers = TransferEvent::parse_batch(&page.events)?;
            for movement in scanner.scan_movements(transfers.iter()) {
                match movement {
                    Movement::In(credit) => credits.push(credit),
                    Movement::Out(debit) => debits.push(debit),
                }
            }

            pages += 1;
            let progress = poller.advance(&page)?;

            match progress {
                Progress::CaughtUp { latest_ledger } => {
                    return Ok(DrainOutcome {
                        credits,
                        debits,
                        pages,
                        caught_up_to: Some(latest_ledger),
                    })
                }
                Progress::MorePending if pages >= max_pages => {
                    return Ok(DrainOutcome {
                        credits,
                        debits,
                        pages,
                        caught_up_to: None,
                    })
                }
                Progress::MorePending => continue,
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct DrainOutcome {
    pub credits: Vec<Credit>,
    /// Withdrawals seen in the same pass.
    pub debits: Vec<Debit>,
    pub pages: usize,
    /// `Some(ledger)` once fully caught up; `None` means more pages remain.
    pub caught_up_to: Option<u32>,
}
