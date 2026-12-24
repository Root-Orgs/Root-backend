//! API key storage and resolution.
//!
//! ```text
//! DATABASE_URL=postgres://postgres:postgres@127.0.0.1/root_dev \
//!   cargo test -p root-store --test api_keys -- --ignored --nocapture
//! ```

use root_store::{api_keys::generate_key, Scope, Store};
use stellar_strkey::Contract;
use uuid::Uuid;

async fn store() -> Store {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let store = Store::connect(&url).await.expect("connect");
    store.migrate().await.expect("migrate");
    store
}

async fn merchant(store: &Store) -> Uuid {
    store
        .create_merchant(&format!("{}@root.test", Uuid::new_v4()), "hash")
        .await
        .expect("merchant")
        .id
}

fn vault_address() -> String {
    let mut id = [0u8; 32];
    id.copy_from_slice(&Uuid::new_v4().as_bytes().repeat(2)[..32]);
    Contract(id).to_string().as_str().to_owned()
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn generated_keys_are_unique_and_network_tagged() {
    let a = generate_key(false);
    let b = generate_key(false);

    assert_ne!(a, b);
    assert!(a.starts_with("rk_test_"));
    assert!(generate_key(true).starts_with("rk_live_"));
    // 32 random bytes, hex encoded.
    assert_eq!(a.len(), "rk_test_".len() + 64);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_key_resolves_to_its_merchant() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let secret = generate_key(false);
    let created = store
        .create_api_key(merchant_id, &secret, Some("backend"), None, Scope::Write)
        .await
        .unwrap();

    let resolved = store.resolve_api_key(&secret).await.unwrap().expect("resolves");
    assert_eq!(resolved.merchant_id, merchant_id);
    assert_eq!(resolved.id, created.id);
    assert_eq!(resolved.scope, Scope::Write);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn the_secret_is_never_stored_or_returned() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let secret = generate_key(false);
    store
        .create_api_key(merchant_id, &secret, None, None, Scope::Read)
        .await
        .unwrap();

    // Only the prefix comes back, and the raw secret is nowhere in the table.
    let listed = store.api_keys_for_merchant(merchant_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(secret.starts_with(&listed[0].key_prefix));
    assert_ne!(listed[0].key_prefix, secret);

    let leaked: Option<String> =
        sqlx::query_scalar("select count(*)::text from api_keys where key_hash = $1")
            .bind(&secret)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(leaked.as_deref(), Some("0"), "raw secret found in key_hash");
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn an_unknown_or_tampered_key_resolves_to_nothing() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let secret = generate_key(false);
    store
        .create_api_key(merchant_id, &secret, None, None, Scope::Write)
        .await
        .unwrap();

    for bad in [
        generate_key(false),
        format!("{secret}x"),
        secret[..secret.len() - 1].to_owned(),
        secret.to_uppercase(),
        String::new(),
    ] {
        assert!(store.resolve_api_key(&bad).await.unwrap().is_none(), "{bad}");
    }
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_revoked_key_stops_working_but_stays_on_record() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let secret = generate_key(false);
    let key = store
        .create_api_key(merchant_id, &secret, None, None, Scope::Write)
        .await
        .unwrap();

    assert!(store.resolve_api_key(&secret).await.unwrap().is_some());
    assert!(store.revoke_api_key(merchant_id, key.id).await.unwrap());
    assert!(store.resolve_api_key(&secret).await.unwrap().is_none());

    // Kept for the audit trail, flagged as revoked.
    let listed = store.api_keys_for_merchant(merchant_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].revoked_at.is_some());

    // Revoking twice is not an error the second time, just a no-op.
    assert!(!store.revoke_api_key(merchant_id, key.id).await.unwrap());
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn one_merchant_cannot_revoke_anothers_key() {
    let store = store().await;
    let mine = merchant(&store).await;
    let theirs = merchant(&store).await;

    let secret = generate_key(false);
    let key = store
        .create_api_key(theirs, &secret, None, None, Scope::Write)
        .await
        .unwrap();

    assert!(!store.revoke_api_key(mine, key.id).await.unwrap());
    // Still live for its real owner.
    assert!(store.resolve_api_key(&secret).await.unwrap().is_some());
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn last_used_is_recorded_on_resolution() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let secret = generate_key(false);
    let key = store
        .create_api_key(merchant_id, &secret, None, None, Scope::Read)
        .await
        .unwrap();
    assert!(key.last_used_at.is_none(), "unused key should have no timestamp");

    store.resolve_api_key(&secret).await.unwrap();

    let listed = store.api_keys_for_merchant(merchant_id).await.unwrap();
    assert!(listed[0].last_used_at.is_some(), "resolution should stamp last_used_at");
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_key_can_be_pinned_to_one_vault() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let vault = store
        .create_vault(merchant_id, &vault_address(), "testnet", None, 1)
        .await
        .unwrap();

    let secret = generate_key(false);
    store
        .create_api_key(merchant_id, &secret, None, Some(vault.id), Scope::Read)
        .await
        .unwrap();

    let resolved = store.resolve_api_key(&secret).await.unwrap().unwrap();
    assert_eq!(resolved.vault_id, Some(vault.id));
    assert_eq!(resolved.scope, Scope::Read);
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn a_merchant_can_own_several_vaults_and_pin_a_key_to_one() {
    // The API filters the vault list by this pin. Without it a key scoped to
    // one vault could still enumerate the others' ids and contract
    // addresses, which is not what "scoped to a single vault" promises.
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let first = store
        .create_vault(merchant_id, &vault_address(), "testnet", Some("one"), 1)
        .await
        .unwrap();
    let second = store
        .create_vault(merchant_id, &vault_address(), "testnet", Some("two"), 1)
        .await
        .unwrap();

    assert_eq!(store.vaults_for_merchant(merchant_id).await.unwrap().len(), 2);

    let secret = generate_key(false);
    store
        .create_api_key(merchant_id, &secret, None, Some(first.id), Scope::Read)
        .await
        .unwrap();

    let resolved = store.resolve_api_key(&secret).await.unwrap().unwrap();
    assert_eq!(resolved.vault_id, Some(first.id));
    assert_ne!(resolved.vault_id, Some(second.id));
}

#[tokio::test]
#[ignore = "needs DATABASE_URL"]
async fn deleting_a_merchant_takes_their_keys_with_it() {
    let store = store().await;
    let merchant_id = merchant(&store).await;

    let secret = generate_key(false);
    store
        .create_api_key(merchant_id, &secret, None, None, Scope::Write)
        .await
        .unwrap();

    sqlx::query("delete from merchants where id = $1")
        .bind(merchant_id)
        .execute(store.pool())
        .await
        .unwrap();

    assert!(store.resolve_api_key(&secret).await.unwrap().is_none());
}
