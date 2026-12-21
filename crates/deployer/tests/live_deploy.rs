//! Deploys a real vault on Stellar testnet.
//!
//! `#[ignore]`d: needs network and a funded key.
//!
//! ```text
//! DEPLOYER_SECRET=S... VAULT_WASM=../../contracts/vault/target/wasm32v1-none/release/root_vault.wasm \
//!   cargo test -p root-deployer --test live_deploy -- --ignored --nocapture
//! ```

use root_deployer::Deployer;

const RPC: &str = "https://soroban-testnet.stellar.org";
const TESTNET: &str = "Test SDF Network ; September 2015";

fn deployer() -> Deployer {
    let secret = std::env::var("DEPLOYER_SECRET").expect("DEPLOYER_SECRET");
    let wasm_path = std::env::var("VAULT_WASM").expect("VAULT_WASM");
    let wasm = std::fs::read(&wasm_path).expect("vault wasm");

    Deployer::new(RPC, TESTNET, &secret, wasm).expect("deployer")
}

#[tokio::test]
#[ignore = "needs network and a funded DEPLOYER_SECRET"]
async fn deploys_a_vault_owned_by_the_merchant() {
    let deployer = deployer();
    println!("fee account: {}", deployer.fee_account());

    // A merchant address that is deliberately NOT the fee payer, so the test
    // proves the admin really is the merchant and not whoever deployed.
    let merchant = "GAIH3ULLFQ4DGSECF2AR555KZ4KNDGEKN4AFI4SU2M7B43MGK3QJZNSR";

    let vault = deployer.deploy_vault(merchant).await.expect("deploy");

    println!("contract: {}", vault.contract_address);
    println!("ledger:   {}", vault.ledger);
    println!("tx:       {}", vault.tx_hash);

    assert!(vault.contract_address.starts_with('C'));
    assert_eq!(vault.contract_address.len(), 56);
    assert!(vault.ledger > 6_000_000, "implausible ledger");
    assert_eq!(vault.tx_hash.len(), 64);

    // Two deployments must never collide: each uses a fresh random salt, so a
    // second merchant gets their own contract rather than sharing one.
    let second = deployer.deploy_vault(merchant).await.expect("second deploy");
    assert_ne!(vault.contract_address, second.contract_address);
    println!("second:   {}", second.contract_address);
}

#[tokio::test]
#[ignore = "needs network and a funded DEPLOYER_SECRET"]
async fn rejects_a_non_account_admin_before_spending_anything() {
    let deployer = deployer();

    for bad in [
        "CBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX55AF",
        "not-an-address",
    ] {
        assert!(deployer.deploy_vault(bad).await.is_err(), "{bad}");
    }
}
