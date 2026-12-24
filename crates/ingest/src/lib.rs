//! Deposit detection for Root.
//!
//! Polls Soroban RPC for Stellar Asset Contract `transfer` events, keeps a
//! durable cursor, and turns each transfer into a credit against a merchant's
//! vault — either for a specific customer (the payment went to their `W...`
//! address) or for the vault itself.

pub mod client;
pub mod event;
pub mod rpc;

use root_mux::{attribute, Attribution};

pub use event::{ParseError, TransferEvent};
pub use client::{ClientError, DrainOutcome, SorobanRpc};
pub use rpc::{cursor_ledger, EventPage, PollError, Poller, Progress};
pub use root_mux::{DepositAddress, MuxError, VaultAddress};

/// A transfer that belongs to a vault we are watching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credit {
    /// `Some(id)` when a customer's deposit address was paid;
    /// `None` when the vault address itself was paid directly.
    pub customer_id: Option<u64>,
    pub amount: i128,
    /// Token contract that emitted the transfer (the SAC).
    pub token: String,
    /// SEP-0011 asset name, e.g. `native`.
    pub asset: String,
    pub from: String,
    pub tx_hash: String,
    pub ledger: u32,
    pub closed_at: String,
    /// RPC event id — unique per event, so it doubles as the idempotency key
    /// for persistence and as the resume cursor.
    pub cursor: String,
}

/// Money leaving a vault.
///
/// The worker already sees these — an admin withdrawal appears in the same
/// event stream with the vault as `from`. Recording them rather than
/// discarding them is what keeps Root's ledger agreeing with the chain, and
/// it needs nobody to report the withdrawal: the chain is the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Debit {
    pub amount: i128,
    pub token: String,
    pub asset: String,
    /// Where the funds went.
    pub to: String,
    pub tx_hash: String,
    pub ledger: u32,
    pub closed_at: String,
    pub cursor: String,
}

/// A transfer that touched a watched vault, in either direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Movement {
    In(Credit),
    Out(Debit),
}

/// Matches a stream of transfer events against one merchant's vault.
#[derive(Clone, Debug)]
pub struct VaultScanner {
    vault: VaultAddress,
    /// The token contracts whose deposits we accept. Empty means accept any,
    /// which is what a demo wants and a production deployment does not.
    accepted_tokens: Vec<String>,
}

impl VaultScanner {
    pub fn new(vault: VaultAddress) -> Self {
        Self {
            vault,
            accepted_tokens: Vec::new(),
        }
    }

    /// Restrict crediting to specific token contracts.
    ///
    /// Without this, anyone can mint a worthless token and pay it into a
    /// customer's deposit address to inflate their balance.
    pub fn accepting(mut self, tokens: impl IntoIterator<Item = String>) -> Self {
        self.accepted_tokens = tokens.into_iter().collect();
        self
    }

    pub fn vault(&self) -> &VaultAddress {
        &self.vault
    }

    fn accepts(&self, token: &str) -> bool {
        self.accepted_tokens.is_empty() || self.accepted_tokens.iter().any(|t| t == token)
    }

    /// Classify a transfer as money into or out of this vault.
    pub fn classify(&self, event: &TransferEvent) -> Option<Movement> {
        if !self.accepts(&event.token) || event.amount <= 0 {
            return None;
        }

        // Outgoing: the vault is the sender. Never a credit — treating it as
        // one would inflate the balance the withdrawal just reduced.
        if event.from == self.vault.to_strkey() {
            return Some(Movement::Out(Debit {
                amount: event.amount,
                token: event.token.clone(),
                asset: event.asset.clone(),
                to: event.to.clone(),
                tx_hash: event.tx_hash.clone(),
                ledger: event.ledger,
                closed_at: event.closed_at.clone(),
                cursor: event.cursor.clone(),
            }));
        }

        self.credit(event).map(Movement::In)
    }

    /// Credit for a single incoming transfer, or `None` if it is not one.
    pub fn credit(&self, event: &TransferEvent) -> Option<Credit> {
        if !self.accepts(&event.token) {
            return None;
        }
        if event.from == self.vault.to_strkey() {
            return None;
        }
        if event.amount <= 0 {
            return None;
        }

        let customer_id = match attribute(&self.vault, &event.to, event.to_muxed_id)? {
            Attribution::Customer(id) => Some(id),
            Attribution::VaultDirect => None,
        };

        Some(Credit {
            customer_id,
            amount: event.amount,
            token: event.token.clone(),
            asset: event.asset.clone(),
            from: event.from.clone(),
            tx_hash: event.tx_hash.clone(),
            ledger: event.ledger,
            closed_at: event.closed_at.clone(),
            cursor: event.cursor.clone(),
        })
    }

    /// Credits for a batch, in event order.
    pub fn scan<'a>(
        &self,
        events: impl IntoIterator<Item = &'a TransferEvent>,
    ) -> Vec<Credit> {
        events.into_iter().filter_map(|e| self.credit(e)).collect()
    }

    /// Both directions for a batch, in event order.
    pub fn scan_movements<'a>(
        &self,
        events: impl IntoIterator<Item = &'a TransferEvent>,
    ) -> Vec<Movement> {
        events.into_iter().filter_map(|e| self.classify(e)).collect()
    }
}
