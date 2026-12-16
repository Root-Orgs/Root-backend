//! Webhook dispatch.
//!
//! Deliberately separate from ingest. If notification were sent inline with
//! crediting, one slow merchant endpoint would stall deposit detection for
//! every vault — the chain does not wait. Ingest writes rows; this drains a
//! queue.

use std::time::Duration;

use root_store::Store;
use root_webhooks::{Attempt, DepositEvent, Sender, MAX_ATTEMPTS};

/// How many deliveries one pass claims.
const BATCH: i64 = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DispatchReport {
    pub delivered: usize,
    pub retrying: usize,
    pub failed: usize,
}

impl DispatchReport {
    pub fn attempted(&self) -> usize {
        self.delivered + self.retrying + self.failed
    }
}

#[derive(Clone, Debug)]
pub struct Dispatcher {
    store: Store,
    sender: Sender,
    interval: Duration,
}

impl Dispatcher {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            sender: Sender::default(),
            interval: Duration::from_secs(2),
        }
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Claim and attempt one batch.
    pub async fn tick(&self) -> Result<DispatchReport, root_store::StoreError> {
        let due = self.store.claim_due_deliveries(BATCH).await?;
        let mut report = DispatchReport::default();

        for delivery in due {
            let event = DepositEvent {
                event: DepositEvent::CONFIRMED.to_owned(),
                deposit_id: delivery.deposit_id,
                vault_id: delivery.vault_id,
                customer_id: delivery.customer_id,
                mux_id: delivery.mux_id,
                amount: delivery.amount.to_string(),
                asset: delivery.asset.clone(),
                token: delivery.token.clone(),
                from: delivery.from_address.clone(),
                tx_hash: delivery.tx_hash.clone(),
                ledger: delivery.ledger,
                closed_at: delivery.closed_at,
            };

            let attempt = match self
                .sender
                .deliver(&delivery.url, &delivery.secret, &event)
                .await
            {
                Ok(attempt) => attempt,
                Err(err) => Attempt::Retry {
                    status: None,
                    error: err.to_string(),
                },
            };

            match attempt {
                Attempt::Delivered { status } => {
                    self.store.mark_delivered(delivery.delivery_id, status).await?;
                    report.delivered += 1;
                }
                Attempt::Retry { status, error } => {
                    let wait = root_webhooks::backoff(delivery.attempts);
                    self.store
                        .mark_retry(
                            delivery.delivery_id,
                            status,
                            &error,
                            wait,
                            MAX_ATTEMPTS,
                        )
                        .await?;

                    if delivery.attempts >= MAX_ATTEMPTS {
                        report.failed += 1;
                        tracing::warn!(
                            delivery_id = %delivery.delivery_id,
                            attempts = delivery.attempts,
                            "giving up on webhook delivery"
                        );
                    } else {
                        report.retrying += 1;
                    }
                }
                // A 4xx means the endpoint understood and refused. Retrying
                // a rejected payload just burns attempts, so stop now.
                Attempt::Permanent { status } => {
                    self.store
                        .mark_permanent_failure(delivery.delivery_id, status)
                        .await?;
                    report.failed += 1;
                }
            }
        }

        Ok(report)
    }

    /// Drain continuously until `shutdown` resolves.
    pub async fn run(self, shutdown: impl std::future::Future<Output = ()>) {
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    tracing::info!("webhook dispatcher shutting down");
                    return;
                }
                _ = tokio::time::sleep(self.interval) => {
                    match self.tick().await {
                        Ok(report) if report.attempted() > 0 => tracing::info!(
                            delivered = report.delivered,
                            retrying = report.retrying,
                            failed = report.failed,
                            "webhook dispatch"
                        ),
                        Ok(_) => {}
                        Err(err) => tracing::error!(%err, "webhook dispatch failed"),
                    }
                }
            }
        }
    }
}
