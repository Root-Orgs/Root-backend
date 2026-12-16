//! Chain-to-database end-to-end.
//!
//! Registers the real vault deployed on Stellar testnet, allocates customers
//! through the normal API path, and runs the worker against live RPC. The
//! deposits it finds were made by actually paying the `W...` addresses the
//! allocator handed out — nothing here is simulated.
//!
//! ```text
//! DATABASE_URL=postgres://postgres:postgres@127.0.0.1/root_dev \
//!   cargo test -p root-worker --test end_to_end -- --ignored --nocapture
//! ```

use root_ingest::SorobanRpc;
use root_store::Store;
use root_worker::Worker;

const RPC: &str = "https://soroban-testnet.stellar.org";
const NATIVE_SAC: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

/// Deployed by this project; admin is the testnet key in the scratchpad.
const ROOT_VAULT: &str = "CBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX55AF";
/// A few ledgers before the deposits, to keep the drain short.
const START_LEDGER: i32 = 6_279_515;

/// Paid on testnet to W(ROOT_VAULT, 1) and W(ROOT_VAULT, 2).
const EXPECTED: [(u64, i128); 2] = [(1, 60_000_000), (2, 25_000_000)];

async fn store() -> Store {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let store = Store::connect(&url).await.expect("connect");
    store.migrate().await.expect("migrate");

    // The vault address is globally unique; clear any previous run.
    sqlx::query("delete from vaults where contract_address = $1")
        .bind(ROOT_VAULT)
        .execute(store.pool())
        .await
        .expect("cleanup");

    store
}

#[tokio::test]
#[ignore = "needs DATABASE_URL and network; events age out of RPC retention"]
async fn a_real_testnet_deposit_reaches_the_database() {
    let store = store().await;

    // 1. A merchant registers their vault.
    let merchant = store
        .create_merchant(&format!("{}@root.test", uuid::Uuid::new_v4()), "hash")
        .await
        .expect("merchant");
    let vault = store
        .create_vault(merchant.id, ROOT_VAULT, "testnet", Some("e2e"), START_LEDGER)
        .await
        .expect("vault");

    // 2. Two customers are issued deposit addresses.
    let alice = store.allocate_customer(vault.id, Some("alice")).await.unwrap();
    let bob = store.allocate_customer(vault.id, Some("bob")).await.unwrap();

    assert_eq!((alice.mux_id, bob.mux_id), (1, 2));
    // These are the exact strings that were paid on testnet.
    assert_eq!(
        alice.deposit_address,
        "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAAAFXCG"
    );
    assert_eq!(
        bob.deposit_address,
        "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAAAIGRG"
    );
    println!("alice {} -> {}", alice.mux_id, alice.deposit_address);
    println!("bob   {} -> {}", bob.mux_id, bob.deposit_address);

    // 3. The worker ingests from the chain.
    let worker = Worker::new(
        store.clone(),
        SorobanRpc::new(RPC),
        vec![NATIVE_SAC.to_owned()],
    )
    .with_max_pages(80);

    let mut credited = 0;
    for pass in 1..=10 {
        let sync = worker.sync_vault(&vault).await.expect("sync");
        credited += sync.recorded.inserted;
        println!(
            "pass {pass}: pages={} inserted={} duplicates={} caught_up={:?}",
            sync.pages, sync.recorded.inserted, sync.recorded.duplicates, sync.caught_up_to
        );
        assert!(!sync.is_stalled(), "ingest stalled: {:?}", sync.stalled);

        if sync.caught_up_to.is_some() && credited >= EXPECTED.len() {
            break;
        }
    }

    // 4. The deposits are attributed to the right customers.
    let balances = store.customer_balances(vault.id, "native").await.unwrap();
    println!("balances: {balances:?}");

    assert_eq!(balances.len(), 2, "both customers should have a balance");
    assert_eq!(balances[0], (alice.id, EXPECTED[0].0, EXPECTED[0].1));
    assert_eq!(balances[1], (bob.id, EXPECTED[1].0, EXPECTED[1].1));

    let total: i128 = EXPECTED.iter().map(|(_, a)| a).sum();
    assert_eq!(store.vault_total(vault.id, "native").await.unwrap(), total);

    // 5. Every deposit carries provenance back to a real transaction.
    for deposit in store.deposits(vault.id, 10).await.unwrap() {
        assert_eq!(deposit.tx_hash.len(), 64);
        assert!(deposit.ledger >= START_LEDGER);
        assert_eq!(deposit.asset, "native");
        assert_eq!(deposit.token, NATIVE_SAC);
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL and network"]
async fn re_running_the_worker_does_not_double_credit() {
    // The crash-recovery path, against the live chain rather than fixtures.
    let store = store().await;

    let merchant = store
        .create_merchant(&format!("{}@root.test", uuid::Uuid::new_v4()), "hash")
        .await
        .unwrap();
    let vault = store
        .create_vault(merchant.id, ROOT_VAULT, "testnet", Some("e2e-replay"), START_LEDGER)
        .await
        .unwrap();
    store.allocate_customer(vault.id, Some("alice")).await.unwrap();
    store.allocate_customer(vault.id, Some("bob")).await.unwrap();

    let worker = Worker::new(store.clone(), SorobanRpc::new(RPC), vec![NATIVE_SAC.to_owned()])
        .with_max_pages(80);

    for _ in 0..8 {
        let sync = worker.sync_vault(&vault).await.unwrap();
        if sync.caught_up_to.is_some() {
            break;
        }
    }
    let after_first = store.vault_total(vault.id, "native").await.unwrap();
    let rows_first = store.deposits(vault.id, 100).await.unwrap().len();
    assert!(after_first > 0, "first run credited nothing");

    // Rewind the cursor to force a full re-drain of the same range.
    store
        .save_cursor(vault.id, &format!("{}-0000000000", (START_LEDGER as u64) << 32), None)
        .await
        .unwrap();

    for _ in 0..8 {
        let sync = worker.sync_vault(&vault).await.unwrap();
        if sync.caught_up_to.is_some() {
            break;
        }
    }

    assert_eq!(
        store.vault_total(vault.id, "native").await.unwrap(),
        after_first,
        "re-ingesting the same range changed the total"
    );
    assert_eq!(store.deposits(vault.id, 100).await.unwrap().len(), rows_first);
}
