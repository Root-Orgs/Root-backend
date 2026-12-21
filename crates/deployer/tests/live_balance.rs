//! Reads real balances from Stellar testnet.
//!
//! ```text
//! cargo test -p root-deployer --test live_balance -- --ignored --nocapture
//! ```

use root_deployer::ChainReader;

const RPC: &str = "https://soroban-testnet.stellar.org";
const NATIVE_SAC: &str = "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC";

/// Funded during the deployment work: 1 XLM in, 0.5 XLM never withdrawn
/// (the attempt was refused for lacking the admin signature).
const FUNDED_VAULT: &str = "CBNIXUMB7VKNOXBMKKS3QZACIWQXHV5W2P36BKZRHJRCOD3LRX4VVT24";

/// Deployed but never paid.
const EMPTY_VAULT: &str = "CA7XAPMOP2Y7AOVPFYH65J4IHWVGN3YN467474J5JMN37KSSI2LWGPKY";

#[tokio::test]
#[ignore = "needs network"]
async fn reads_a_funded_vault_balance() {
    let reader = ChainReader::new(RPC);
    let balance = reader
        .balance_of(NATIVE_SAC, FUNDED_VAULT)
        .await
        .expect("read balance");

    println!("on-chain balance: {balance} stroops");
    assert!(balance > 0, "expected a funded vault, got {balance}");
}

#[tokio::test]
#[ignore = "needs network"]
async fn an_address_that_never_received_reads_as_zero() {
    // No ledger entry exists. That is a zero balance, not a failure.
    let reader = ChainReader::new(RPC);
    assert_eq!(
        reader.balance_of(NATIVE_SAC, EMPTY_VAULT).await.unwrap(),
        0
    );
}

#[tokio::test]
#[ignore = "needs network"]
async fn rejects_addresses_that_are_not_contracts() {
    let reader = ChainReader::new(RPC);

    for bad in [
        "GAIH3ULLFQ4DGSECF2AR555KZ4KNDGEKN4AFI4SU2M7B43MGK3QJZNSR",
        "nonsense",
    ] {
        assert!(reader.balance_of(NATIVE_SAC, bad).await.is_err(), "{bad}");
        assert!(reader.balance_of(bad, FUNDED_VAULT).await.is_err(), "{bad}");
    }
}
