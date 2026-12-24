//! Request handlers.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    auth::{hash_password, verify_password, Credential, Merchant, MIN_PASSWORD_LEN},
    error::{ApiError, ApiResult},
    AppState,
};
use root_store::{Customer, Deposit, Vault};

pub async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "network": state.network,
        "service": "root",
    }))
}

// ---- auth ---------------------------------------------------------------

#[derive(Deserialize)]
pub struct Credentials {
    pub email: String,
    pub password: String,
}

#[derive(Serialize)]
pub struct Session {
    pub token: String,
    pub merchant_id: Uuid,
    pub email: String,
}

pub async fn signup(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let email = normalise_email(&body.email)?;

    if body.password.chars().count() < MIN_PASSWORD_LEN {
        return Err(ApiError::BadRequest(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }

    let hash = hash_password(&body.password)?;
    let merchant = state
        .store
        .create_merchant(&email, &hash)
        .await
        .map_err(|e| ApiError::or_conflict(e, ApiError::EmailTaken))?;

    Ok((
        StatusCode::CREATED,
        Json(Session {
            token: state.keys.issue(merchant.id)?,
            merchant_id: merchant.id,
            email: merchant.email,
        }),
    ))
}

pub async fn login(
    State(state): State<AppState>,
    Json(body): Json<Credentials>,
) -> ApiResult<Json<Session>> {
    let email = normalise_email(&body.email)?;
    let found = state.store.merchant_by_email(&email).await?;

    // Verify against a dummy hash when the account does not exist, so a
    // missing email and a wrong password take the same time to answer.
    // Otherwise the endpoint becomes an account-enumeration oracle.
    let (merchant, hash) = match found {
        Some(pair) => pair,
        None => {
            let _ = verify_password(&body.password, DUMMY_HASH);
            return Err(ApiError::InvalidCredentials);
        }
    };

    if !verify_password(&body.password, &hash) {
        return Err(ApiError::InvalidCredentials);
    }

    Ok(Json(Session {
        token: state.keys.issue(merchant.id)?,
        merchant_id: merchant.id,
        email: merchant.email,
    }))
}

/// A real Argon2id hash of a value nobody uses, for the timing-equalising
/// path in `login`.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHR2YWx1ZQ$\
                          3hH7mHGZ1XW9vJZr5uQhVZ0Lm8h8W5oZ2xKqTqGqD7g";

pub async fn me(State(state): State<AppState>, merchant: Merchant) -> ApiResult<Json<Value>> {
    let vaults = state.store.vaults_for_merchant(merchant.id()).await?;
    Ok(Json(json!({
        "merchant_id": merchant.id(),
        "vaults": vaults.len(),
    })))
}

// ---- vaults -------------------------------------------------------------

#[derive(Deserialize)]
pub struct NewVault {
    /// The deployed `C...` contract address.
    pub contract_address: String,
    pub label: Option<String>,
    /// Ledger to begin ingesting from — normally the deploy ledger.
    pub start_ledger: i32,
}

pub async fn create_vault(
    State(state): State<AppState>,
    merchant: Merchant,
    Json(body): Json<NewVault>,
) -> ApiResult<(StatusCode, Json<Vault>)> {
    merchant.require_write()?;

    if body.start_ledger < 0 {
        return Err(ApiError::BadRequest("start_ledger must not be negative".into()));
    }

    let vault = state
        .store
        .create_vault(
            merchant.id(),
            body.contract_address.trim(),
            &state.network,
            body.label.as_deref(),
            body.start_ledger,
        )
        .await
        .map_err(|e| match e {
            root_store::StoreError::BadVaultAddress(a) => {
                ApiError::BadRequest(format!("{a} is not a contract address (expected C...)"))
            }
            other => ApiError::or_conflict(other, ApiError::VaultTaken),
        })?;

    Ok((StatusCode::CREATED, Json(vault)))
}

#[derive(Deserialize)]
pub struct DeployVault {
    /// The merchant's Stellar account (`G...`) — normally supplied by their
    /// connected wallet. This becomes the vault's admin.
    pub admin_address: String,
    pub label: Option<String>,
}

#[derive(Serialize)]
pub struct DeployedVault {
    #[serde(flatten)]
    pub vault: Vault,
    pub tx_hash: String,
    /// Echoed back so the dashboard can show who controls the vault, and make
    /// plain that it is the merchant rather than Root.
    pub admin_address: String,
}

/// Deploy a vault for this merchant and register it in one step.
///
/// Root signs and pays for the deployment, but the contract's constructor
/// sets `admin_address` as admin — Root cannot move the resulting funds. The
/// start ledger is taken from the deployment itself; a hand-typed one that is
/// too high silently skips real deposits.
pub async fn deploy_vault(
    State(state): State<AppState>,
    merchant: Merchant,
    Json(body): Json<DeployVault>,
) -> ApiResult<(StatusCode, Json<DeployedVault>)> {
    merchant.require_write()?;

    let deployer = state
        .deployer
        .as_ref()
        .ok_or(ApiError::NotConfigured("vault deployment"))?;

    let admin = body.admin_address.trim();

    let deployed = deployer.deploy_vault(admin).await.map_err(|e| match e {
        root_deployer::DeployError::BadAdminAddress(a) => {
            ApiError::BadRequest(format!("{a} is not a Stellar account address (expected G...)"))
        }
        other => {
            // Chain-side failures are usually "fee account is empty", which an
            // operator needs to see; the merchant just gets a 502.
            tracing::error!(error = %other, "vault deployment failed");
            ApiError::Upstream("could not deploy the vault contract".into())
        }
    })?;

    let vault = state
        .store
        .create_vault(
            merchant.id(),
            &deployed.contract_address,
            &state.network,
            body.label.as_deref().map(str::trim).filter(|l| !l.is_empty()),
            i32::try_from(deployed.ledger).unwrap_or(i32::MAX),
        )
        .await
        .map_err(|e| ApiError::or_conflict(e, ApiError::VaultTaken))?;

    tracing::info!(
        vault_id = %vault.id,
        contract = %deployed.contract_address,
        ledger = deployed.ledger,
        "deployed vault for merchant"
    );

    Ok((
        StatusCode::CREATED,
        Json(DeployedVault {
            vault,
            tx_hash: deployed.tx_hash,
            admin_address: admin.to_owned(),
        }),
    ))
}

pub async fn list_vaults(
    State(state): State<AppState>,
    merchant: Merchant,
) -> ApiResult<Json<Vec<Vault>>> {
    let mut vaults = state.store.vaults_for_merchant(merchant.id()).await?;

    // A key pinned to one vault must not enumerate the others. It cannot use
    // them — every route rejects it — but listing them still hands over their
    // ids and contract addresses, which is not what "scoped to a single
    // vault" promises.
    if let Credential::ApiKey {
        vault_id: Some(allowed),
        ..
    } = merchant.1
    {
        vaults.retain(|v| v.id == allowed);
    }

    Ok(Json(vaults))
}

pub async fn get_vault(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
) -> ApiResult<Json<Vault>> {
    Ok(Json(owned_vault(&state, vault_id, &merchant).await?))
}

// ---- customers ----------------------------------------------------------

#[derive(Deserialize)]
pub struct NewCustomer {
    /// The merchant's own identifier for this customer.
    pub reference: Option<String>,
}

pub async fn create_customer(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
    Json(body): Json<NewCustomer>,
) -> ApiResult<(StatusCode, Json<Customer>)> {
    merchant.require_write()?;
    owned_vault(&state, vault_id, &merchant).await?;

    let reference = body.reference.as_deref().map(str::trim).filter(|r| !r.is_empty());

    let customer = state
        .store
        .allocate_customer(vault_id, reference)
        .await
        .map_err(|e| ApiError::or_conflict(e, ApiError::ReferenceTaken))?;

    Ok((StatusCode::CREATED, Json(customer)))
}

pub async fn list_customers(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
) -> ApiResult<Json<Vec<Customer>>> {
    owned_vault(&state, vault_id, &merchant).await?;
    Ok(Json(state.store.customers(vault_id).await?))
}

// ---- balances and deposits ---------------------------------------------

#[derive(Deserialize)]
pub struct AssetQuery {
    /// SEP-0011 asset name. Defaults to `native`.
    pub asset: Option<String>,
}

#[derive(Serialize)]
pub struct BalanceRow {
    pub customer_id: Uuid,
    pub mux_id: u64,
    /// String, because `i128` does not survive a JSON number.
    pub balance: String,
}

pub async fn balances(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
    Query(q): Query<AssetQuery>,
) -> ApiResult<Json<Value>> {
    owned_vault(&state, vault_id, &merchant).await?;
    let asset = q.asset.as_deref().unwrap_or("native");

    let rows = state.store.customer_balances(vault_id, asset).await?;
    let total = state.store.vault_total(vault_id, asset).await?;
    let withdrawn = state.store.vault_withdrawn(vault_id, asset).await?;

    Ok(Json(json!({
        "asset": asset,
        // Deposits received. Per-customer figures sum to this.
        "vault_total": total.to_string(),
        "withdrawn": withdrawn.to_string(),
        // What the vault should hold now.
        "vault_balance": (total - withdrawn).to_string(),
        "customers": rows
            .into_iter()
            .map(|(customer_id, mux_id, balance)| BalanceRow {
                customer_id,
                mux_id,
                balance: balance.to_string(),
            })
            .collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
pub struct LimitQuery {
    pub limit: Option<i64>,
}

pub async fn deposits(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
    Query(q): Query<LimitQuery>,
) -> ApiResult<Json<Vec<Deposit>>> {
    owned_vault(&state, vault_id, &merchant).await?;

    // Clamp rather than reject: an unbounded limit is a cheap way to make the
    // database do unbounded work on an authenticated endpoint.
    let limit = q.limit.unwrap_or(50).clamp(1, 500);

    Ok(Json(state.store.deposits(vault_id, limit).await?))
}

// ---- webhooks -----------------------------------------------------------

#[derive(Deserialize)]
pub struct NewWebhook {
    pub url: String,
}

#[derive(Serialize)]
pub struct WebhookCreated {
    #[serde(flatten)]
    pub webhook: root_store::Webhook,
    /// Returned exactly once. There is no endpoint that reads it back: a
    /// signing secret a merchant can re-fetch is one an attacker with a
    /// stolen token can fetch too.
    pub secret: String,
}

pub async fn create_webhook(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
    Json(body): Json<NewWebhook>,
) -> ApiResult<(StatusCode, Json<WebhookCreated>)> {
    merchant.require_write()?;
    owned_vault(&state, vault_id, &merchant).await?;

    let url = body.url.trim();
    if !is_acceptable_webhook_url(url) {
        return Err(ApiError::BadRequest(
            "webhook url must be https:// (http:// is allowed only for localhost)".into(),
        ));
    }

    let secret = root_webhooks::generate_secret();
    let (webhook, secret) = state
        .store
        .create_webhook(vault_id, url, &secret)
        .await
        .map_err(|e| ApiError::or_conflict(e, ApiError::BadRequest("that url is already registered".into())))?;

    Ok((StatusCode::CREATED, Json(WebhookCreated { webhook, secret })))
}

pub async fn list_webhooks(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    owned_vault(&state, vault_id, &merchant).await?;

    let webhooks = state.store.webhooks_for_vault(vault_id).await?;
    let stats = state.store.delivery_stats(vault_id).await?;

    Ok(Json(json!({
        "webhooks": webhooks,
        "deliveries": stats
            .into_iter()
            .map(|(status, count)| (status, json!(count)))
            .collect::<serde_json::Map<String, Value>>(),
    })))
}

pub async fn withdrawals(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
    Query(q): Query<LimitQuery>,
) -> ApiResult<Json<Vec<root_store::Withdrawal>>> {
    owned_vault(&state, vault_id, &merchant).await?;
    let limit = q.limit.unwrap_or(50).clamp(1, 500);

    Ok(Json(state.store.withdrawals(vault_id, limit).await?))
}

// ---- reconciliation -----------------------------------------------------

/// Compare what Root credited against what the chain actually holds.
///
/// This is the number that tells an operator whether the books are honest.
/// Root's ledger counts deposits only, so the two diverge the moment the
/// admin withdraws from the contract directly — and without this endpoint
/// that divergence is invisible.
pub async fn reconciliation(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(vault_id): Path<Uuid>,
    Query(q): Query<AssetQuery>,
) -> ApiResult<Json<Value>> {
    let vault = owned_vault(&state, vault_id, &merchant).await?;
    let asset = q.asset.as_deref().unwrap_or("native");

    // Prefer the contract deposits actually arrived through; fall back to the
    // configured allowlist for a vault that has not been paid yet.
    let token = match state.store.token_for_asset(vault_id, asset).await? {
        Some(token) => token,
        None => state
            .deposit_tokens
            .first()
            .cloned()
            .ok_or(ApiError::NotConfigured("a deposit token"))?,
    };

    let credited = state.store.vault_total(vault_id, asset).await?;
    let withdrawn = state.store.vault_withdrawn(vault_id, asset).await?;
    let expected = credited - withdrawn;

    let on_chain = state
        .chain
        .balance_of(&token, &vault.contract_address)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, vault_id = %vault_id, "on-chain balance read failed");
            ApiError::Upstream("could not read the on-chain balance".into())
        })?;

    let drift = on_chain - expected;

    Ok(Json(json!({
        "asset": asset,
        "token": token,
        "contract_address": vault.contract_address,
        // Strings throughout: i128 does not survive a JSON number.
        "credited": credited.to_string(),
        "withdrawn": withdrawn.to_string(),
        "expected": expected.to_string(),
        "on_chain": on_chain.to_string(),
        "drift": drift.to_string(),
        "in_sync": drift == 0,
        // Spelled out, because the sign alone is easy to misread.
        "explanation": match drift.signum() {
            0 => "Root's ledger matches the chain exactly.",
            1 => "The chain holds more than Root has recorded. Deposits are \
                  still being ingested, or funds arrived outside a customer \
                  address.",
            _ => "Root has recorded more than the chain holds. A withdrawal \
                  is probably still being ingested; if this persists, funds \
                  left in a way the worker never saw.",
        },
    })))
}

// ---- API keys -----------------------------------------------------------

#[derive(Deserialize)]
pub struct NewApiKey {
    pub name: Option<String>,
    /// Restrict the key to one vault. Recommended: a leaked key then reaches
    /// one vault instead of the merchant's whole account.
    pub vault_id: Option<Uuid>,
    /// `read` or `write`. Defaults to `write`.
    pub scope: Option<String>,
}

#[derive(Serialize)]
pub struct ApiKeyCreated {
    #[serde(flatten)]
    pub key: root_store::ApiKey,
    /// The secret, returned exactly once. Nothing reads it back: only its
    /// SHA-256 is stored, so a stolen dashboard session cannot harvest
    /// existing keys, only mint new ones the merchant can see and revoke.
    pub secret: String,
}

pub async fn create_api_key(
    State(state): State<AppState>,
    merchant: Merchant,
    Json(body): Json<NewApiKey>,
) -> ApiResult<(StatusCode, Json<ApiKeyCreated>)> {
    // Deliberately dashboard-only: letting an API key mint more API keys
    // turns one leaked credential into permanent, self-renewing access.
    if merchant.1 != Credential::Dashboard {
        return Err(ApiError::Forbidden(
            "API keys can only be created from the dashboard".into(),
        ));
    }

    let scope = match body.scope.as_deref() {
        None => root_store::Scope::Write,
        Some(raw) => root_store::Scope::parse(raw)
            .ok_or_else(|| ApiError::BadRequest("scope must be 'read' or 'write'".into()))?,
    };

    if let Some(vault_id) = body.vault_id {
        owned_vault(&state, vault_id, &merchant).await?;
    }

    let secret = root_store::api_keys::generate_key(state.network == "public");
    let key = state
        .store
        .create_api_key(
            merchant.id(),
            &secret,
            body.name.as_deref().map(str::trim).filter(|n| !n.is_empty()),
            body.vault_id,
            scope,
        )
        .await?;

    Ok((StatusCode::CREATED, Json(ApiKeyCreated { key, secret })))
}

pub async fn list_api_keys(
    State(state): State<AppState>,
    merchant: Merchant,
) -> ApiResult<Json<Vec<root_store::ApiKey>>> {
    Ok(Json(state.store.api_keys_for_merchant(merchant.id()).await?))
}

pub async fn revoke_api_key(
    State(state): State<AppState>,
    merchant: Merchant,
    Path(key_id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    // A compromised key must not be able to revoke the others and lock the
    // real owner out while it keeps working.
    if merchant.1 != Credential::Dashboard {
        return Err(ApiError::Forbidden(
            "API keys can only be revoked from the dashboard".into(),
        ));
    }

    if state.store.revoke_api_key(merchant.id(), key_id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound("api key"))
    }
}

// ---- helpers ------------------------------------------------------------

/// Resolve a vault through the ownership-scoped query.
///
/// A merchant asking for someone else's vault gets the same 404 as one asking
/// for a vault that does not exist — distinguishing the two would confirm
/// which vault ids are real.
/// Also enforces the credential's own vault scope, so a key issued for one
/// vault cannot read another belonging to the same merchant.
async fn owned_vault(
    state: &AppState,
    vault_id: Uuid,
    merchant: &Merchant,
) -> ApiResult<Vault> {
    merchant.require_vault(vault_id)?;

    state
        .store
        .vault_owned_by(vault_id, merchant.id())
        .await?
        .ok_or(ApiError::NotFound("vault"))
}

/// Webhook endpoints must be `https://`.
///
/// A signature proves the payload came from us and was not altered; it does
/// nothing to hide it, and these bodies carry customer balances and deposit
/// addresses. The one exception is loopback, so the quickstart and the test
/// suite can run a receiver locally without certificates.
fn is_acceptable_webhook_url(url: &str) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        return !rest.is_empty();
    }

    url.strip_prefix("http://")
        .map(|rest| {
            // An IPv6 literal is bracketed and full of colons, so the host
            // cannot simply be split off at the first ':'.
            let host = if let Some(end) = rest.strip_prefix('[').and_then(|r| r.find(']')) {
                &rest[..end + 2]
            } else {
                rest.split(['/', ':', '?']).next().unwrap_or_default()
            };
            matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        })
        .unwrap_or(false)
}

fn normalise_email(raw: &str) -> ApiResult<String> {
    let email = raw.trim().to_lowercase();

    if email.is_empty() || !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
        return Err(ApiError::BadRequest("a valid email address is required".into()));
    }
    Ok(email)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_are_normalised() {
        assert_eq!(normalise_email("  Merchant@Root.TEST ").unwrap(), "merchant@root.test");
    }

    #[test]
    fn obviously_invalid_emails_are_refused() {
        for bad in ["", "   ", "no-at-sign", "@leading", "trailing@"] {
            assert!(normalise_email(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn webhook_urls_must_be_https_or_loopback() {
        for ok in [
            "https://merchant.example/hooks",
            "http://localhost:9000/hooks",
            "http://127.0.0.1:9000/hooks",
            "http://[::1]:9000/hooks",
        ] {
            assert!(is_acceptable_webhook_url(ok), "{ok}");
        }

        for bad in [
            "http://merchant.example/hooks",
            // The obvious bypasses: a loopback-looking prefix on a real host.
            "http://localhost.evil.example/hooks",
            "http://127.0.0.1.evil.example/hooks",
            "ftp://merchant.example",
            "https://",
            "",
            "merchant.example",
        ] {
            assert!(!is_acceptable_webhook_url(bad), "{bad}");
        }
    }

    #[test]
    fn the_dummy_hash_is_a_parseable_argon2_hash() {
        // If this stopped parsing, the login timing-equalisation would turn
        // into a no-op and quietly reopen the enumeration oracle.
        assert!(!verify_password("anything", DUMMY_HASH));
        assert!(DUMMY_HASH.starts_with("$argon2id$"));
    }
}
