//! Root's REST API.
//!
//! A merchant signs up, registers their deployed vault contract, and then
//! calls `POST /v1/vaults/:id/customers` once per customer to get a `W...`
//! deposit address. Everything after that is read-only reporting over what
//! the ingest worker found on-chain.

pub mod auth;
pub mod error;
pub mod routes;

use std::{sync::Arc, time::Duration};

use axum::{
    http::StatusCode,
    routing::{delete, get, post},
    Router,
};
use tower_http::{
    cors::{Any, CorsLayer},
    limit::RequestBodyLimitLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

use root_deployer::{ChainReader, Deployer};
use root_store::Store;

pub use auth::Keys;
pub use error::{ApiError, ApiResult};

/// Largest request body accepted. Every endpoint takes a small JSON object;
/// anything larger is a mistake or an attempt to exhaust memory.
const MAX_BODY_BYTES: usize = 32 * 1024;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub keys: Keys,
    pub network: String,
    /// Deploys vaults on a merchant's behalf. `None` when no deployer key is
    /// configured — the deploy endpoint then returns 501 rather than 500, so
    /// an operator can tell "not set up" from "broken".
    pub deployer: Option<Arc<Deployer>>,
    /// Reads chain state. Needs no key, so reconciliation works on a
    /// deployment with no `DEPLOYER_SECRET`.
    pub chain: Arc<ChainReader>,
    /// SAC contracts credited as deposits, used as a fallback when a vault
    /// has no deposits yet to infer the token from.
    pub deposit_tokens: Vec<String>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("network", &self.network)
            .finish_non_exhaustive()
    }
}

/// Build the router.
///
/// `cors` is passed in rather than hardcoded: the dashboard's origin differs
/// per deployment, and a permissive default that reaches production is how a
/// credential-bearing API ends up readable by any website.
pub fn router(state: AppState, cors: CorsLayer) -> Router {
    Router::new()
        .route("/health", get(routes::health))
        // auth
        .route("/v1/auth/signup", post(routes::signup))
        .route("/v1/auth/login", post(routes::login))
        .route("/v1/auth/me", get(routes::me))
        // vaults
        .route("/v1/vaults", post(routes::create_vault).get(routes::list_vaults))
        .route("/v1/vaults/deploy", post(routes::deploy_vault))
        .route("/v1/vaults/{vault_id}", get(routes::get_vault))
        // customers and their deposit addresses
        .route(
            "/v1/vaults/{vault_id}/customers",
            post(routes::create_customer).get(routes::list_customers),
        )
        // reporting
        .route("/v1/vaults/{vault_id}/balances", get(routes::balances))
        .route("/v1/vaults/{vault_id}/deposits", get(routes::deposits))
        .route("/v1/vaults/{vault_id}/withdrawals", get(routes::withdrawals))
        .route(
            "/v1/vaults/{vault_id}/reconciliation",
            get(routes::reconciliation),
        )
        .route(
            "/v1/vaults/{vault_id}/webhooks",
            post(routes::create_webhook).get(routes::list_webhooks),
        )
        // API keys
        .route(
            "/v1/api-keys",
            post(routes::create_api_key).get(routes::list_api_keys),
        )
        .route("/v1/api-keys/{key_id}", delete(routes::revoke_api_key))
        .layer(TraceLayer::new_for_http())
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
        .layer(cors)
        .with_state(state)
}

/// Permissive CORS, for local development only.
pub fn dev_cors() -> CorsLayer {
    CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
}
