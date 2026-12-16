//! Webhook registration and the delivery queue.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

use crate::{models::parse_i128, models::parse_u64, Result, Store, StoreError};

#[derive(Clone, Debug, Serialize)]
pub struct Webhook {
    pub id: Uuid,
    pub vault_id: Uuid,
    pub url: String,
    pub active: bool,
    pub created_at: DateTime<Utc>,
}

/// A delivery that is due, joined with everything needed to send it.
#[derive(Clone, Debug)]
pub struct DueDelivery {
    pub delivery_id: Uuid,
    pub webhook_id: Uuid,
    pub url: String,
    pub secret: String,
    pub attempts: i32,
    // deposit payload
    pub deposit_id: Uuid,
    pub vault_id: Uuid,
    pub customer_id: Option<Uuid>,
    pub mux_id: Option<u64>,
    pub amount: i128,
    pub asset: String,
    pub token: String,
    pub from_address: String,
    pub tx_hash: String,
    pub ledger: i32,
    pub closed_at: DateTime<Utc>,
}

impl Store {
    /// Register an endpoint. Returns the webhook and its secret — the only
    /// time the secret is readable through the API.
    pub async fn create_webhook(
        &self,
        vault_id: Uuid,
        url: &str,
        secret: &str,
    ) -> Result<(Webhook, String)> {
        let row = sqlx::query(
            "insert into webhooks (vault_id, url, secret) values ($1, $2, $3)
             returning id, vault_id, url, active, created_at",
        )
        .bind(vault_id)
        .bind(url)
        .bind(secret)
        .fetch_one(&self.pool)
        .await?;

        Ok((
            Webhook {
                id: row.try_get("id")?,
                vault_id: row.try_get("vault_id")?,
                url: row.try_get("url")?,
                active: row.try_get("active")?,
                created_at: row.try_get("created_at")?,
            },
            secret.to_owned(),
        ))
    }

    pub async fn webhooks_for_vault(&self, vault_id: Uuid) -> Result<Vec<Webhook>> {
        let rows = sqlx::query(
            "select id, vault_id, url, active, created_at
             from webhooks where vault_id = $1 order by created_at",
        )
        .bind(vault_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|row| {
                Ok(Webhook {
                    id: row.try_get("id")?,
                    vault_id: row.try_get("vault_id")?,
                    url: row.try_get("url")?,
                    active: row.try_get("active")?,
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect()
    }

    /// Queue a notification for every (active webhook × deposit) pair that
    /// does not already have one.
    ///
    /// Set-based and idempotent, so it is safe to call after every ingest
    /// tick: a deposit re-read from the chain after a crash finds its
    /// delivery row already present and does not fire a second notification.
    /// Merchants credit customer accounts off these, so a duplicate is a
    /// duplicate credit.
    pub async fn enqueue_deliveries(&self, vault_id: Uuid) -> Result<u64> {
        let result = sqlx::query(
            "insert into webhook_deliveries (webhook_id, deposit_id)
             select w.id, d.id
             from deposits d
             join webhooks w on w.vault_id = d.vault_id and w.active
             where d.vault_id = $1
               and not exists (
                   select 1 from webhook_deliveries x
                   where x.webhook_id = w.id and x.deposit_id = d.id
               )
             on conflict (webhook_id, deposit_id) do nothing",
        )
        .bind(vault_id)
        .execute(&self.pool)
        .await?;

        Ok(result.rows_affected())
    }

    /// Claim deliveries that are due.
    ///
    /// `for update skip locked` lets several dispatchers run at once without
    /// two of them grabbing the same row and sending the notification twice.
    pub async fn claim_due_deliveries(&self, limit: i64) -> Result<Vec<DueDelivery>> {
        let rows = sqlx::query(
            "with due as (
                 select id from webhook_deliveries
                 where status = 'pending' and next_attempt <= now()
                 order by next_attempt
                 limit $1
                 for update skip locked
             )
             update webhook_deliveries wd
             set attempts = wd.attempts + 1
             from due
             where wd.id = due.id
             returning wd.id as delivery_id, wd.webhook_id, wd.deposit_id, wd.attempts",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let delivery_id: Uuid = row.try_get("delivery_id")?;
            let webhook_id: Uuid = row.try_get("webhook_id")?;
            let deposit_id: Uuid = row.try_get("deposit_id")?;
            let attempts: i32 = row.try_get("attempts")?;

            let detail = sqlx::query(
                "select w.url, w.secret,
                        d.vault_id, d.customer_id, d.mux_id::text as mux_id,
                        d.amount::text as amount, d.asset, d.token,
                        d.from_address, d.tx_hash, d.ledger, d.closed_at
                 from webhooks w, deposits d
                 where w.id = $1 and d.id = $2",
            )
            .bind(webhook_id)
            .bind(deposit_id)
            .fetch_optional(&self.pool)
            .await?;

            let Some(detail) = detail else { continue };
            let mux_id: Option<String> = detail.try_get("mux_id")?;

            out.push(DueDelivery {
                delivery_id,
                webhook_id,
                url: detail.try_get("url")?,
                secret: detail.try_get("secret")?,
                attempts,
                deposit_id,
                vault_id: detail.try_get("vault_id")?,
                customer_id: detail.try_get("customer_id")?,
                mux_id: mux_id.map(|v| parse_u64(v, "mux_id")).transpose()?,
                amount: parse_i128(detail.try_get("amount")?, "amount")?,
                asset: detail.try_get("asset")?,
                token: detail.try_get("token")?,
                from_address: detail.try_get("from_address")?,
                tx_hash: detail.try_get("tx_hash")?,
                ledger: detail.try_get("ledger")?,
                closed_at: detail.try_get("closed_at")?,
            });
        }

        Ok(out)
    }

    pub async fn mark_delivered(&self, delivery_id: Uuid, status: u16) -> Result<()> {
        sqlx::query(
            "update webhook_deliveries
             set status = 'delivered', delivered_at = now(), last_status = $2, last_error = null
             where id = $1",
        )
        .bind(delivery_id)
        .bind(status as i32)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Schedule another attempt, or give up once `max_attempts` is reached.
    pub async fn mark_retry(
        &self,
        delivery_id: Uuid,
        status: Option<u16>,
        error: &str,
        retry_in: std::time::Duration,
        max_attempts: i32,
    ) -> Result<()> {
        sqlx::query(
            "update webhook_deliveries
             set status = case when attempts >= $4 then 'failed' else 'pending' end,
                 next_attempt = now() + make_interval(secs => $2),
                 last_status = $3,
                 last_error = $5
             where id = $1",
        )
        .bind(delivery_id)
        .bind(retry_in.as_secs() as f64)
        .bind(status.map(|s| s as i32))
        .bind(max_attempts)
        // Error text comes from a merchant-controlled endpoint; cap it so a
        // hostile responder cannot write unbounded data into our database.
        .bind(truncate(error, 500))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn mark_permanent_failure(&self, delivery_id: Uuid, status: u16) -> Result<()> {
        sqlx::query(
            "update webhook_deliveries
             set status = 'failed', last_status = $2,
                 last_error = 'endpoint rejected the delivery'
             where id = $1",
        )
        .bind(delivery_id)
        .bind(status as i32)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Delivery counts by status, for the dashboard.
    pub async fn delivery_stats(&self, vault_id: Uuid) -> Result<Vec<(String, i64)>> {
        let rows = sqlx::query(
            "select wd.status, count(*) as n
             from webhook_deliveries wd
             join webhooks w on w.id = wd.webhook_id
             where w.vault_id = $1
             group by wd.status order by wd.status",
        )
        .bind(vault_id)
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|row| Ok((row.try_get("status")?, row.try_get("n")?)))
            .collect::<std::result::Result<Vec<_>, sqlx::Error>>()
            .map_err(StoreError::from)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    s.chars().take(max).collect()
}
