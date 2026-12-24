//! The deposit ingest worker.
//!
//! One pass per vault: resume from the stored cursor, drain whatever RPC has,
//! write the credits, then save the new cursor.
//!
//! **That order is the whole design.** Credits commit first and the cursor
//! moves second, so a crash in between replays a range that was already
//! written — which the unique constraint on `deposits.event_cursor` absorbs.
//! The other order would advance past deposits that were never recorded, and
//! nothing downstream would ever notice the gap.

pub mod dispatch;

use std::time::Duration;

use root_ingest::{
    ClientError, PollError, Poller, SorobanRpc, VaultAddress, VaultScanner,
};
use root_store::{RecordOutcome, Store, StoreError, Vault};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error(transparent)]
    Store(#[from] StoreError),

    #[error(transparent)]
    Client(#[from] ClientError),

    #[error("vault {vault_id} has an unparseable address {address:?}")]
    BadVaultAddress { vault_id: Uuid, address: String },
}

/// Outcome of syncing one vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultSync {
    pub vault_id: Uuid,
    pub recorded: RecordOutcome,
    /// Withdrawals seen leaving the vault in this pass.
    pub debited: RecordOutcome,
    pub pages: usize,
    /// `Some(ledger)` when fully caught up, `None` when more pages remain.
    pub caught_up_to: Option<u32>,
    /// Set when the stored cursor fell outside RPC retention. The cursor is
    /// deliberately left untouched: advancing it would paper over a gap that
    /// has to be backfilled from the chain.
    pub stalled: Option<String>,
}

impl VaultSync {
    pub fn is_stalled(&self) -> bool {
        self.stalled.is_some()
    }
}

#[derive(Clone, Debug, Default)]
pub struct TickReport {
    pub vaults: Vec<VaultSync>,
}

impl TickReport {
    pub fn credited(&self) -> usize {
        self.vaults.iter().map(|v| v.recorded.inserted).sum()
    }

    pub fn stalled(&self) -> impl Iterator<Item = &VaultSync> {
        self.vaults.iter().filter(|v| v.is_stalled())
    }
}

#[derive(Clone, Debug)]
pub struct Worker {
    store: Store,
    rpc: SorobanRpc,
    /// SAC contracts whose transfers count as deposits.
    tokens: Vec<String>,
    poll_interval: Duration,
    max_pages: usize,
    concurrency: usize,
}

impl Worker {
    pub fn new(store: Store, rpc: SorobanRpc, tokens: Vec<String>) -> Self {
        Self {
            store,
            rpc,
            tokens,
            poll_interval: Duration::from_secs(5),
            // Bounded work per vault per tick, so a vault with a long
            // backlog yields the loop instead of monopolising it.
            max_pages: 20,
            concurrency: 8,
        }
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    pub fn with_max_pages(mut self, pages: usize) -> Self {
        self.max_pages = pages.max(1);
        self
    }

    /// How many vaults to sync at once.
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }

    /// Sync one vault.
    pub async fn sync_vault(&self, vault: &Vault) -> Result<VaultSync, WorkerError> {
        let address = VaultAddress::parse(&vault.contract_address).map_err(|_| {
            WorkerError::BadVaultAddress {
                vault_id: vault.id,
                address: vault.contract_address.clone(),
            }
        })?;

        let scanner = VaultScanner::new(address).accepting(self.tokens.clone());

        let mut poller = match self.store.cursor(vault.id).await? {
            Some(cursor) => Poller::resume(self.tokens.clone(), cursor),
            None => Poller::from_ledger(self.tokens.clone(), vault.start_ledger.max(0) as u32),
        };

        let outcome = match self.rpc.drain(&mut poller, &scanner, self.max_pages).await {
            Ok(outcome) => outcome,
            // Neither of these is recoverable by polling: the ledgers are
            // simply no longer served. Leave the cursor where it is and
            // surface the gap; advancing past it would hide missing deposits.
            Err(ClientError::Poll(
                err @ (PollError::CursorExpired { .. } | PollError::StartLedgerExpired { .. }),
            )) => {
                tracing::warn!(vault_id = %vault.id, %err, "ingest stalled: ledgers outside RPC retention");
                return Ok(VaultSync {
                    vault_id: vault.id,
                    recorded: RecordOutcome::default(),
                    debited: RecordOutcome::default(),
                    pages: 0,
                    caught_up_to: None,
                    stalled: Some(err.to_string()),
                });
            }
            Err(other) => return Err(other.into()),
        };

        // Credits and debits first...
        let recorded = self.store.record_credits(vault.id, &outcome.credits).await?;
        let debited = self.store.record_debits(vault.id, &outcome.debits).await?;

        // ...cursor second. A crash between these replays; it never skips.
        if let Some(cursor) = poller.cursor() {
            self.store
                .save_cursor(vault.id, cursor, outcome.caught_up_to.map(|l| l as i32))
                .await?;
        }

        // Queue notifications for anything newly recorded. Idempotent, so a
        // replayed range does not fire a second notification.
        if recorded.inserted > 0 {
            if let Err(err) = self.store.enqueue_deliveries(vault.id).await {
                tracing::error!(vault_id = %vault.id, %err, "queueing webhooks failed");
            }
        }

        if debited.inserted > 0 {
            tracing::info!(
                vault_id = %vault.id,
                withdrawals = debited.inserted,
                "recorded withdrawals"
            );
        }

        if recorded.inserted > 0 {
            tracing::info!(
                vault_id = %vault.id,
                credited = recorded.inserted,
                duplicates = recorded.duplicates,
                unattributed = recorded.unattributed,
                "recorded deposits"
            );
        }

        Ok(VaultSync {
            vault_id: vault.id,
            recorded,
            debited,
            pages: outcome.pages,
            caught_up_to: outcome.caught_up_to,
            stalled: None,
        })
    }

    /// One pass over every vault.
    ///
    /// Vaults are synced **concurrently**, with bounded parallelism. Doing
    /// this sequentially starves every vault behind a lagging one: a single
    /// merchant registering a vault thousands of ledgers in the past would
    /// consume the whole tick draining history, and newly registered vaults
    /// at the back of the queue would never be reached at all. Syncing is
    /// almost entirely waiting on RPC, so overlapping it costs nothing.
    ///
    /// A single failing vault is logged and skipped, so one bad contract
    /// address cannot halt ingestion for everyone else.
    pub async fn tick(&self) -> Result<TickReport, WorkerError> {
        let vaults = self.store.all_vaults().await?;
        let mut pending = tokio::task::JoinSet::new();
        let mut report = TickReport::default();

        for chunk in vaults.chunks(self.concurrency.max(1)) {
            for vault in chunk {
                let worker = self.clone();
                let vault = vault.clone();
                pending.spawn(async move {
                    let id = vault.id;
                    (id, worker.sync_vault(&vault).await)
                });
            }

            while let Some(joined) = pending.join_next().await {
                match joined {
                    Ok((_, Ok(sync))) => report.vaults.push(sync),
                    Ok((vault_id, Err(err))) => {
                        tracing::error!(%vault_id, %err, "vault sync failed");
                    }
                    Err(err) => tracing::error!(%err, "vault sync task panicked"),
                }
            }
        }

        Ok(report)
    }

    /// Poll forever, until `shutdown` resolves.
    pub async fn run(self, shutdown: impl std::future::Future<Output = ()>) {
        tokio::pin!(shutdown);

        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    tracing::info!("ingest worker shutting down");
                    return;
                }
                _ = tokio::time::sleep(self.poll_interval) => {
                    match self.tick().await {
                        Ok(report) if report.credited() > 0 => {
                            tracing::info!(credited = report.credited(), "tick");
                        }
                        Ok(_) => {}
                        Err(err) => tracing::error!(%err, "tick failed"),
                    }
                }
            }
        }
    }
}

pub use dispatch::{DispatchReport, Dispatcher};
