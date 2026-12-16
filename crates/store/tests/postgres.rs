//! Store tests against a real Postgres.
//!
//! `#[ignore]`d so a clone without a database still passes `cargo test`. Run:
//!
//! ```text
//! createdb root_dev
//! DATABASE_URL=postgres://postgres:postgres@127.0.0.1/root_dev \
//!   cargo test -p root-store --test postgres -- --ignored --nocapture
//! ```

use root_ingest::Credit;
use root_store::Store;
use stellar_strkey::Contract;
use uuid::Uuid;

const NATIVE_SAC: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

async fn store() -> Store {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for these tests");
    let store = Store::connect(&url).await.expect("connect");
    store.migrate().await.expect("migrate");

    // Clear anything a previous run left behind. Cleaning up at the *start*
    // rather than the end survives a panicking test, and orphaned vaults are
    // not inert: the ingest worker will keep trying to sync every one of
    // them, which is how a dev database quietly turns into a backlog.
    sqlx::query("delete from merchants where email like '%@root.test'")
        .execute(store.pool())
        .await
        .expect("cleanup");

    store
}

/// A distinct, checksum-valid `C...` address per test, so tests sharing one
/// database cannot collide on the unique constraint.
fn unique_vault_address() -> String {
    let mut id = [0u8; 32];
    id.copy_from_slice(&Uuid::new_v4().as_bytes().repeat(2)[..32]);
    Contract(id).to_string().as_str().to_owned()
}

async fn fixture(store: &Store) -> (Uuid, String) {
    let merchant = store
        .create_merchant(&format!("{}@root.test", Uuid::new_v4()), "argon2-hash")
        .await
        .expect("merchant");

    let address = unique_vault_address();
    let vault = store
        .create_vault(merchant.id, &address, "testnet", Some("acme"), 6_269_343)
        .await
        .expect("vault");

    (vault.id, address)
}

fn credit(cursor: &str, mux_id: Option<u64>, amount: i128) -> Credit {
    Credit {
        customer_id: mux_id,
        amount,
        token: NATIVE_SAC.to_owned(),
        asset: "native".to_owned(),
        from: "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG".to_owned(),
        tx_hash: "8edf3304c329aaf5dfce2dfd3280eecde4cda8fbaca2e4954e5316882a9eb54b".to_owned(),
        ledger: 6_269_343,
        closed_at: "2026-12-15T21:32:48Z".to_owned(),
        cursor: cursor.to_owned(),
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn allocates_sequential_ids_and_matching_addresses() {
    let store = store().await;
    let (vault_id, address) = fixture(&store).await;

    let vault = root_mux::VaultAddress::parse(&address).unwrap();

    for expected in 1..=5u64 {
        let customer = store.allocate_customer(vault_id, None).await.expect("allocate");
        assert_eq!(customer.mux_id, expected);
        // The stored address must equal what the mux crate derives, or the
        // API would hand out an address ingest never matches.
        assert_eq!(customer.deposit_address, vault.deposit_address(expected).strkey);
        assert!(customer.deposit_address.starts_with('W'));
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn ids_are_never_reused() {
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    let mut seen = Vec::new();
    for _ in 0..10 {
        seen.push(store.allocate_customer(vault_id, None).await.unwrap().mux_id);
    }

    let mut sorted = seen.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), seen.len(), "allocator handed out a duplicate id");
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn concurrent_allocation_never_collides() {
    // Two customers sharing a mux id would silently merge their balances.
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    let mut tasks = Vec::new();
    for _ in 0..25 {
        let store = store.clone();
        tasks.push(tokio::spawn(async move {
            store.allocate_customer(vault_id, None).await.unwrap().mux_id
        }));
    }

    let mut ids = Vec::new();
    for t in tasks {
        ids.push(t.await.unwrap());
    }

    ids.sort_unstable();
    let unique = {
        let mut u = ids.clone();
        u.dedup();
        u
    };
    assert_eq!(unique.len(), 25, "concurrent allocation produced duplicates: {ids:?}");
    assert_eq!(ids, (1..=25).collect::<Vec<u64>>());
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn replaying_a_cursor_cannot_double_credit() {
    // The crash-recovery case: the worker re-drains a range it already wrote.
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    for _ in 0..3 {
        store.allocate_customer(vault_id, None).await.unwrap();
    }

    let credits = vec![
        credit("0026926623152455680-0000000000", Some(1), 25_000_000),
        credit("0026926644627283968-0000000000", Some(2), 13_000_000),
        credit("0026926653217275904-0000000000", Some(3), 7_000_000),
    ];

    let first = store.record_credits(vault_id, &credits).await.unwrap();
    assert_eq!(first.inserted, 3);
    assert_eq!(first.duplicates, 0);

    let replay = store.record_credits(vault_id, &credits).await.unwrap();
    assert_eq!(replay.inserted, 0, "a replay must insert nothing");
    assert_eq!(replay.duplicates, 3);

    // The total is what matters: it must not have moved.
    assert_eq!(store.vault_total(vault_id, "native").await.unwrap(), 45_000_000);
    assert_eq!(store.deposits(vault_id, 100).await.unwrap().len(), 3);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn credits_land_on_the_right_customers() {
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    let a = store.allocate_customer(vault_id, Some("alice")).await.unwrap();
    let b = store.allocate_customer(vault_id, Some("bob")).await.unwrap();

    store
        .record_credits(
            vault_id,
            &[
                credit("cursor-a-1", Some(a.mux_id), 25_000_000),
                credit("cursor-b-1", Some(b.mux_id), 13_000_000),
                credit("cursor-a-2", Some(a.mux_id), 2_000_000),
            ],
        )
        .await
        .unwrap();

    let balances = store.customer_balances(vault_id, "native").await.unwrap();
    assert_eq!(balances.len(), 2);
    assert_eq!(balances[0], (a.id, a.mux_id, 27_000_000));
    assert_eq!(balances[1], (b.id, b.mux_id, 13_000_000));
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn deposits_to_unissued_ids_are_kept_but_unattributed() {
    // Someone can pay W(vault, 999999) without us ever issuing it. That money
    // exists; dropping the row would make the books disagree with the chain.
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    let outcome = store
        .record_credits(
            vault_id,
            &[
                credit("cursor-unknown", Some(999_999), 5_000_000),
                credit("cursor-direct", None, 1_000_000),
            ],
        )
        .await
        .unwrap();

    assert_eq!(outcome.inserted, 2);
    assert_eq!(outcome.unattributed, 2);

    let deposits = store.deposits(vault_id, 10).await.unwrap();
    assert!(deposits.iter().all(|d| d.customer_id.is_none()));
    assert_eq!(deposits.iter().find(|d| d.mux_id == Some(999_999)).map(|d| d.amount), Some(5_000_000));
    assert_eq!(deposits.iter().find(|d| d.mux_id.is_none()).map(|d| d.amount), Some(1_000_000));

    // Counted in the vault total, excluded from every customer balance.
    assert_eq!(store.vault_total(vault_id, "native").await.unwrap(), 6_000_000);
    assert!(store.customer_balances(vault_id, "native").await.unwrap().is_empty());
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn handles_mux_ids_above_the_signed_64_bit_range() {
    // u64::MAX does not fit in bigint; it must survive the numeric round-trip.
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    store
        .record_credits(vault_id, &[credit("cursor-max", Some(u64::MAX), 1)])
        .await
        .unwrap();

    let deposits = store.deposits(vault_id, 10).await.unwrap();
    assert_eq!(deposits[0].mux_id, Some(u64::MAX));
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn handles_amounts_beyond_64_bits() {
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    let huge = i128::from(u64::MAX) * 1_000;
    store
        .record_credits(vault_id, &[credit("cursor-huge", None, huge)])
        .await
        .unwrap();

    assert_eq!(store.vault_total(vault_id, "native").await.unwrap(), huge);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn rejects_a_vault_address_that_is_not_a_contract() {
    let store = store().await;
    let merchant = store
        .create_merchant(&format!("{}@root.test", Uuid::new_v4()), "hash")
        .await
        .unwrap();

    // A W... address is not a vault; neither is junk.
    for bad in [
        "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAB6XCL6",
        "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG",
        "nonsense",
    ] {
        assert!(
            store.create_vault(merchant.id, bad, "testnet", None, 1).await.is_err(),
            "accepted {bad}"
        );
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn cursor_round_trips_and_overwrites() {
    let store = store().await;
    let (vault_id, _) = fixture(&store).await;

    assert_eq!(store.cursor(vault_id).await.unwrap(), None);

    store.save_cursor(vault_id, "cursor-1", Some(6_269_343)).await.unwrap();
    assert_eq!(store.cursor(vault_id).await.unwrap().as_deref(), Some("cursor-1"));

    store.save_cursor(vault_id, "cursor-2", Some(6_269_400)).await.unwrap();
    assert_eq!(store.cursor(vault_id).await.unwrap().as_deref(), Some("cursor-2"));
}
