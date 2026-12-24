//! Postgres persistence for Root.
//!
//! Queries are built at runtime rather than with `sqlx::query!`, so the
//! workspace compiles without a live database or a checked-in offline cache —
//! anyone cloning the repo can `cargo build` immediately.
//!
//! Two numeric types need care. Mux ids are `u64` and deposit amounts are
//! `i128`; neither fits a signed 64-bit column, so both live in `numeric` and
//! cross the boundary as text. That is exact, unlike a float round-trip.

use chrono::{DateTime, Utc};
use root_ingest::{Credit, Debit};
use root_mux::VaultAddress;
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use uuid::Uuid;

pub mod api_keys;
pub mod models;
pub mod webhooks;

pub use models::{Customer, Deposit, Merchant, Vault, Withdrawal};
pub use api_keys::{ApiKey, ResolvedKey, Scope};
pub use webhooks::{DueDelivery, Webhook};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),

    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("vault {0} has no on-chain address we can parse")]
    BadVaultAddress(String),

    #[error("numeric column {column} held {value:?}, which is out of range")]
    NumericOutOfRange { column: &'static str, value: String },

    #[error("mux id allocator for vault {0} is exhausted")]
    AllocatorExhausted(Uuid),
}

impl StoreError {
    /// True when the database refused a duplicate on a unique index.
    ///
    /// Lets callers answer "that email is taken" with a 409 without needing
    /// to know sqlx or Postgres error codes.
    pub fn is_unique_violation(&self) -> bool {
        matches!(
            self,
            Self::Db(sqlx::Error::Database(db)) if db.code().as_deref() == Some("23505")
        )
    }
}

pub(crate) type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Debug)]
pub struct Store {
    pool: PgPool,
}

/// What `record_credits` actually did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordOutcome {
    /// Deposits written for the first time.
    pub inserted: usize,
    /// Credits already present under the same event cursor — a replayed
    /// cursor after a crash, not an error.
    pub duplicates: usize,
    /// Deposits recorded against a mux id this vault never issued.
    pub unattributed: usize,
}

impl Store {
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(url)
            .await?;
        Ok(Self { pool })
    }

    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn migrate(&self) -> Result<()> {
        sqlx::migrate!("./migrations").run(&self.pool).await?;
        Ok(())
    }

    // ---- merchants -------------------------------------------------------

    pub async fn create_merchant(&self, email: &str, password_hash: &str) -> Result<Merchant> {
        let row = sqlx::query(
            "insert into merchants (email, password_hash) values ($1, $2)
             returning id, email, created_at",
        )
        .bind(email)
        .bind(password_hash)
        .fetch_one(&self.pool)
        .await?;

        Ok(Merchant {
            id: row.try_get("id")?,
            email: row.try_get("email")?,
            created_at: row.try_get("created_at")?,
        })
    }

    pub async fn merchant_by_email(&self, email: &str) -> Result<Option<(Merchant, String)>> {
        let row = sqlx::query(
            "select id, email, password_hash, created_at from merchants where email = $1",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|row| {
            Ok((
                Merchant {
                    id: row.try_get("id")?,
                    email: row.try_get("email")?,
                    created_at: row.try_get("created_at")?,
                },
                row.try_get::<String, _>("password_hash")?,
            ))
        })
        .transpose()
    }

    // ---- vaults ----------------------------------------------------------

    pub async fn create_vault(
        &self,
        merchant_id: Uuid,
        contract_address: &str,
        network: &str,
        label: Option<&str>,
        start_ledger: i32,
    ) -> Result<Vault> {
        // Reject an unusable address here rather than discovering it in the
        // ingest worker, where it would stall a vault silently.
        VaultAddress::parse(contract_address)
            .map_err(|_| StoreError::BadVaultAddress(contract_address.to_owned()))?;

        let row = sqlx::query(
            "insert into vaults (merchant_id, contract_address, network, label, start_ledger)
             values ($1, $2, $3, $4, $5)
             returning id, merchant_id, contract_address, network, label, start_ledger, created_at",
        )
        .bind(merchant_id)
        .bind(contract_address)
        .bind(network)
        .bind(label)
        .bind(start_ledger)
        .fetch_one(&self.pool)
        .await?;

        Vault::from_row(&row)
    }

    pub async fn vault(&self, id: Uuid) -> Result<Option<Vault>> {
        let row = sqlx::query(
            "select id, merchant_id, contract_address, network, label, start_ledger, created_at
             from vaults where id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(Vault::from_row).transpose()
    }

    /// Fetch a vault *only* if this merchant owns it.
    ///
    /// Every authenticated route resolves vaults through here. Looking a
    /// vault up by id alone and checking ownership afterwards is how one
    /// merchant ends up reading another's deposit history: the check is easy
    /// to forget on the fifth handler. Scoping the query makes forgetting it
    /// impossible.
    pub async fn vault_owned_by(&self, id: Uuid, merchant_id: Uuid) -> Result<Option<Vault>> {
        let row = sqlx::query(
            "select id, merchant_id, contract_address, network, label, start_ledger, created_at
             from vaults where id = $1 and merchant_id = $2",
        )
        .bind(id)
        .bind(merchant_id)
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(Vault::from_row).transpose()
    }

    pub async fn vaults_for_merchant(&self, merchant_id: Uuid) -> Result<Vec<Vault>> {
        let rows = sqlx::query(
            "select id, merchant_id, contract_address, network, label, start_ledger, created_at
             from vaults where merchant_id = $1 order by created_at",
        )
        .bind(merchant_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Vault::from_row).collect()
    }

    /// Every vault the ingest worker should be watching.
    pub async fn all_vaults(&self) -> Result<Vec<Vault>> {
        let rows = sqlx::query(
            "select id, merchant_id, contract_address, network, label, start_ledger, created_at
             from vaults order by created_at",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Vault::from_row).collect()
    }

    // ---- customers -------------------------------------------------------

    /// Issue a customer a deposit address.
    ///
    /// Allocation is a single atomic statement: concurrent requests cannot be
    /// handed the same mux id, which would silently merge two customers'
    /// balances. Ids are never reused, even if a customer is deleted — the
    /// chain has a long memory and a late deposit to a recycled address would
    /// land on the wrong person.
    pub async fn allocate_customer(
        &self,
        vault_id: Uuid,
        reference: Option<&str>,
    ) -> Result<Customer> {
        let mut tx = self.pool.begin().await?;

        let row = sqlx::query(
            "update vaults set next_mux_id = next_mux_id + 1
             where id = $1
             returning next_mux_id - 1 as mux_id, contract_address",
        )
        .bind(vault_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(StoreError::AllocatorExhausted(vault_id))?;

        let mux_id: i64 = row.try_get("mux_id")?;
        let contract: String = row.try_get("contract_address")?;
        let mux_id = u64::try_from(mux_id).map_err(|_| StoreError::NumericOutOfRange {
            column: "next_mux_id",
            value: mux_id.to_string(),
        })?;

        let vault = VaultAddress::parse(&contract)
            .map_err(|_| StoreError::BadVaultAddress(contract.clone()))?;
        let deposit_address = vault.deposit_address(mux_id).strkey;

        let row = sqlx::query(
            "insert into customers (vault_id, mux_id, reference, deposit_address)
             values ($1, $2::text::numeric, $3, $4)
             returning id, vault_id, mux_id::text as mux_id, reference, deposit_address, created_at",
        )
        .bind(vault_id)
        .bind(mux_id.to_string())
        .bind(reference)
        .bind(&deposit_address)
        .fetch_one(&mut *tx)
        .await?;

        let customer = Customer::from_row(&row)?;
        tx.commit().await?;
        Ok(customer)
    }

    pub async fn customers(&self, vault_id: Uuid) -> Result<Vec<Customer>> {
        let rows = sqlx::query(
            "select id, vault_id, mux_id::text as mux_id, reference, deposit_address, created_at
             from customers where vault_id = $1 order by mux_id",
        )
        .bind(vault_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Customer::from_row).collect()
    }

    pub async fn customer_by_mux_id(&self, vault_id: Uuid, mux_id: u64) -> Result<Option<Customer>> {
        let row = sqlx::query(
            "select id, vault_id, mux_id::text as mux_id, reference, deposit_address, created_at
             from customers where vault_id = $1 and mux_id = $2::text::numeric",
        )
        .bind(vault_id)
        .bind(mux_id.to_string())
        .fetch_optional(&self.pool)
        .await?;

        row.as_ref().map(Customer::from_row).transpose()
    }

    // ---- deposits --------------------------------------------------------

    /// Persist credits from the ingest worker.
    ///
    /// `on conflict (event_cursor) do nothing` is the whole idempotency
    /// story: the worker may legitimately replay a cursor after a crash, and
    /// crediting twice would invent money. The database refuses it rather
    /// than trusting application logic to notice.
    pub async fn record_credits(
        &self,
        vault_id: Uuid,
        credits: &[Credit],
    ) -> Result<RecordOutcome> {
        let mut outcome = RecordOutcome::default();
        if credits.is_empty() {
            return Ok(outcome);
        }

        let mut tx = self.pool.begin().await?;

        for credit in credits {
            // Resolve the chain's mux id to one of our customers, if we ever
            // issued it. An unknown id is still recorded, just unattributed.
            let customer_id: Option<Uuid> = match credit.customer_id {
                Some(mux_id) => {
                    let found = sqlx::query(
                        "select id from customers
                         where vault_id = $1 and mux_id = $2::text::numeric",
                    )
                    .bind(vault_id)
                    .bind(mux_id.to_string())
                    .fetch_optional(&mut *tx)
                    .await?;

                    match found {
                        Some(row) => Some(row.try_get("id")?),
                        None => {
                            outcome.unattributed += 1;
                            None
                        }
                    }
                }
                None => {
                    outcome.unattributed += 1;
                    None
                }
            };

            let closed_at: DateTime<Utc> = credit
                .closed_at
                .parse()
                .unwrap_or_else(|_| Utc::now());

            let inserted = sqlx::query(
                "insert into deposits (
                     vault_id, customer_id, mux_id, event_cursor, tx_hash, ledger,
                     closed_at, token, asset, amount, from_address
                 )
                 values ($1, $2, $3::text::numeric, $4, $5, $6, $7, $8, $9, $10::text::numeric, $11)
                 on conflict (event_cursor) do nothing
                 returning id",
            )
            .bind(vault_id)
            .bind(customer_id)
            .bind(credit.customer_id.map(|m| m.to_string()))
            .bind(&credit.cursor)
            .bind(&credit.tx_hash)
            .bind(credit.ledger as i32)
            .bind(closed_at)
            .bind(&credit.token)
            .bind(&credit.asset)
            .bind(credit.amount.to_string())
            .bind(&credit.from)
            .fetch_optional(&mut *tx)
            .await?;

            if inserted.is_some() {
                outcome.inserted += 1;
            } else {
                outcome.duplicates += 1;
            }
        }

        tx.commit().await?;
        Ok(outcome)
    }

    /// Persist withdrawals seen on-chain.
    ///
    /// Same unique-cursor idempotency as deposits: a replayed range must not
    /// debit the vault twice.
    pub async fn record_debits(&self, vault_id: Uuid, debits: &[Debit]) -> Result<RecordOutcome> {
        let mut outcome = RecordOutcome::default();
        if debits.is_empty() {
            return Ok(outcome);
        }

        let mut tx = self.pool.begin().await?;

        for debit in debits {
            let closed_at: DateTime<Utc> =
                debit.closed_at.parse().unwrap_or_else(|_| Utc::now());

            let inserted = sqlx::query(
                "insert into withdrawals (
                     vault_id, event_cursor, tx_hash, ledger, closed_at,
                     token, asset, amount, to_address
                 )
                 values ($1, $2, $3, $4, $5, $6, $7, $8::text::numeric, $9)
                 on conflict (event_cursor) do nothing
                 returning id",
            )
            .bind(vault_id)
            .bind(&debit.cursor)
            .bind(&debit.tx_hash)
            .bind(debit.ledger as i32)
            .bind(closed_at)
            .bind(&debit.token)
            .bind(&debit.asset)
            .bind(debit.amount.to_string())
            .bind(&debit.to)
            .fetch_optional(&mut *tx)
            .await?;

            if inserted.is_some() {
                outcome.inserted += 1;
            } else {
                outcome.duplicates += 1;
            }
        }

        tx.commit().await?;
        Ok(outcome)
    }

    /// Total withdrawn from a vault for one asset.
    pub async fn vault_withdrawn(&self, vault_id: Uuid, asset: &str) -> Result<i128> {
        let row = sqlx::query(
            "select coalesce(sum(amount), 0)::text as total
             from withdrawals where vault_id = $1 and asset = $2",
        )
        .bind(vault_id)
        .bind(asset)
        .fetch_one(&self.pool)
        .await?;

        models::parse_i128(row.try_get("total")?, "total")
    }

    /// Deposits minus withdrawals — what the vault should actually hold.
    pub async fn vault_balance(&self, vault_id: Uuid, asset: &str) -> Result<i128> {
        Ok(self.vault_total(vault_id, asset).await?
            - self.vault_withdrawn(vault_id, asset).await?)
    }

    /// Withdrawal history, most recent first.
    pub async fn withdrawals(&self, vault_id: Uuid, limit: i64) -> Result<Vec<Withdrawal>> {
        let rows = sqlx::query(
            "select id, vault_id, event_cursor, tx_hash, ledger, closed_at,
                    token, asset, amount::text as amount, to_address
             from withdrawals where vault_id = $1
             order by ledger desc, event_cursor desc
             limit $2",
        )
        .bind(vault_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Withdrawal::from_row).collect()
    }

    pub async fn deposits(&self, vault_id: Uuid, limit: i64) -> Result<Vec<Deposit>> {
        let rows = sqlx::query(
            "select id, vault_id, customer_id, mux_id::text as mux_id, event_cursor, tx_hash,
                    ledger, closed_at, token, asset, amount::text as amount, from_address
             from deposits where vault_id = $1
             order by ledger desc, event_cursor desc
             limit $2",
        )
        .bind(vault_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        rows.iter().map(Deposit::from_row).collect()
    }

    /// Per-customer totals for one asset, highest first.
    pub async fn customer_balances(
        &self,
        vault_id: Uuid,
        asset: &str,
    ) -> Result<Vec<(Uuid, u64, i128)>> {
        let rows = sqlx::query(
            "select c.id, c.mux_id::text as mux_id, sum(d.amount)::text as total
             from customers c
             join deposits d on d.customer_id = c.id
             where c.vault_id = $1 and d.asset = $2
             group by c.id, c.mux_id
             order by sum(d.amount) desc",
        )
        .bind(vault_id)
        .bind(asset)
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|row| {
                let id: Uuid = row.try_get("id")?;
                let mux_id = models::parse_u64(row.try_get("mux_id")?, "mux_id")?;
                let total = models::parse_i128(row.try_get("total")?, "total")?;
                Ok((id, mux_id, total))
            })
            .collect()
    }

    /// The token contract deposits of `asset` actually arrived through.
    ///
    /// Taken from recorded deposits rather than configuration, so
    /// reconciliation compares against the contract the money really moved
    /// on, even if the server's allowlist has since changed.
    pub async fn token_for_asset(&self, vault_id: Uuid, asset: &str) -> Result<Option<String>> {
        let row = sqlx::query(
            "select token from deposits
             where vault_id = $1 and asset = $2
             order by ledger desc limit 1",
        )
        .bind(vault_id)
        .bind(asset)
        .fetch_optional(&self.pool)
        .await?;

        row.map(|r| r.try_get("token")).transpose().map_err(Into::into)
    }

    /// Total credited to a vault for one asset.
    pub async fn vault_total(&self, vault_id: Uuid, asset: &str) -> Result<i128> {
        let row = sqlx::query(
            "select coalesce(sum(amount), 0)::text as total
             from deposits where vault_id = $1 and asset = $2",
        )
        .bind(vault_id)
        .bind(asset)
        .fetch_one(&self.pool)
        .await?;

        models::parse_i128(row.try_get("total")?, "total")
    }

    // ---- ingest cursors --------------------------------------------------

    pub async fn cursor(&self, vault_id: Uuid) -> Result<Option<String>> {
        let row = sqlx::query("select cursor from ingest_cursors where vault_id = $1")
            .bind(vault_id)
            .fetch_optional(&self.pool)
            .await?;

        row.map(|r| r.try_get("cursor")).transpose().map_err(Into::into)
    }

    pub async fn save_cursor(
        &self,
        vault_id: Uuid,
        cursor: &str,
        last_ledger: Option<i32>,
    ) -> Result<()> {
        sqlx::query(
            "insert into ingest_cursors (vault_id, cursor, last_ledger, updated_at)
             values ($1, $2, $3, now())
             on conflict (vault_id)
             do update set cursor = excluded.cursor,
                           last_ledger = excluded.last_ledger,
                           updated_at = now()",
        )
        .bind(vault_id)
        .bind(cursor)
        .bind(last_ledger)
        .execute(&self.pool)
        .await?;

        Ok(())
    }
}
