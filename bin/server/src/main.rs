//! Root: API + deposit ingest in one process.

use std::{env, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use root_api::{dev_cors, router, AppState, Keys};
use root_deployer::{ChainReader, Deployer};
use root_ingest::SorobanRpc;
use root_store::Store;
use root_worker::{Dispatcher, Worker};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Refuse to boot with a signing secret an attacker could guess. A weak
/// secret lets anyone mint a token for any merchant, which is total
/// compromise of every vault's reporting.
const MIN_SECRET_LEN: usize = 32;

struct Config {
    database_url: String,
    bind_addr: String,
    jwt_secret: String,
    rpc_url: String,
    network: String,
    network_passphrase: String,
    deployer_secret: Option<String>,
    tokens: Vec<String>,
    poll_interval: Duration,
}

fn load_config() -> Result<Config> {
    // Load .env if one is present. Real environment variables still win, so a
    // deployment that sets them directly is unaffected, and a stale .env on a
    // developer's machine cannot override what the platform injected.
    match dotenvy::dotenv() {
        Ok(path) => tracing::info!(path = %path.display(), "loaded .env"),
        Err(err) if err.not_found() => {}
        Err(err) => tracing::warn!(%err, "could not read .env"),
    }

    let jwt_secret = env::var("JWT_SECRET").context("JWT_SECRET must be set")?;
    if jwt_secret.len() < MIN_SECRET_LEN {
        bail!("JWT_SECRET must be at least {MIN_SECRET_LEN} characters");
    }

    let tokens: Vec<String> = env::var("DEPOSIT_TOKENS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect();

    // An empty allowlist credits transfers of *any* token, including ones an
    // attacker mints for free. Fine for a local demo, never for a deployment.
    if tokens.is_empty() {
        tracing::warn!(
            "DEPOSIT_TOKENS is empty - every token contract will be credited. \
             Set it to the SAC addresses you actually accept."
        );
    }

    Ok(Config {
        database_url: env::var("DATABASE_URL").context("DATABASE_URL must be set")?,
        bind_addr: env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".into()),
        jwt_secret,
        rpc_url: env::var("SOROBAN_RPC_URL")
            .unwrap_or_else(|_| "https://soroban-testnet.stellar.org".into()),
        network: env::var("STELLAR_NETWORK").unwrap_or_else(|_| "testnet".into()),
        network_passphrase: env::var("STELLAR_NETWORK_PASSPHRASE")
            .unwrap_or_else(|_| "Test SDF Network ; September 2015".into()),
        // Optional: without it the deploy endpoint reports 501 and merchants
        // can still register a contract they deployed themselves.
        deployer_secret: env::var("DEPLOYER_SECRET").ok().filter(|s| !s.is_empty()),
        tokens,
        poll_interval: Duration::from_secs(
            env::var("POLL_INTERVAL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5),
        ),
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into()))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = load_config()?;

    let store = Store::connect(&config.database_url)
        .await
        .context("connecting to Postgres")?;
    store.migrate().await.context("running migrations")?;
    tracing::info!("migrations applied");

    // The vault wasm is embedded at build time so a deployment never depends
    // on a build step, a file path, or a toolchain being present at runtime.
    const VAULT_WASM: &[u8] = include_bytes!("../../../contracts/vault/root_vault.wasm");

    let deployer = match &config.deployer_secret {
        Some(secret) => {
            let deployer = Deployer::new(
                &config.rpc_url,
                &config.network_passphrase,
                secret,
                VAULT_WASM.to_vec(),
            )
            .context("building the vault deployer")?;

            tracing::info!(fee_account = %deployer.fee_account(), "vault deployment enabled");
            Some(Arc::new(deployer))
        }
        None => {
            tracing::warn!(
                "DEPLOYER_SECRET is unset - merchants must deploy their own vault contract"
            );
            None
        }
    };

    let state = AppState {
        store: store.clone(),
        keys: Keys::new(config.jwt_secret.as_bytes()),
        network: config.network.clone(),
        deployer,
        chain: Arc::new(ChainReader::new(&config.rpc_url)),
        deposit_tokens: config.tokens.clone(),
    };

    let store_for_dispatch = store.clone();
    let worker = Worker::new(
        store,
        SorobanRpc::new(&config.rpc_url),
        config.tokens.clone(),
    )
    .with_poll_interval(config.poll_interval);

    let dispatcher = Dispatcher::new(store_for_dispatch);

    let listener = tokio::net::TcpListener::bind(&config.bind_addr)
        .await
        .with_context(|| format!("binding {}", config.bind_addr))?;

    tracing::info!(
        addr = %config.bind_addr,
        network = %config.network,
        rpc = %config.rpc_url,
        tokens = config.tokens.len(),
        "root is up"
    );

    // Both halves stop on the same signal: a worker that outlives the API
    // would keep writing to a database nobody is reading from, and an API
    // that outlives the worker serves balances that silently stop updating.
    let api = axum::serve(listener, router(state, dev_cors()))
        .with_graceful_shutdown(shutdown_signal());
    let ingest = worker.run(shutdown_signal());
    // Dispatch runs alongside ingest rather than inside it: a slow merchant
    // endpoint must never stall deposit detection.
    let dispatch = dispatcher.run(shutdown_signal());

    let (api_result, _, _) = tokio::join!(api, ingest, dispatch);
    api_result.context("API server failed")?;

    tracing::info!("shutdown complete");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
