#![cfg(test)]

use super::*;
use soroban_sdk::{
    testutils::Address as _,
    token::{StellarAssetClient, TokenClient},
    Address, Env, MuxedAddress,
};

/// A valid CAP-84 muxed contract address (`W...`), customer id 1001.
/// Used to prove the withdrawal path accepts a muxed destination.
const W_CUSTOMER_1001: &str =
    "WA6EUBUDBJHXTMTJCPE7GDXBOAJTPRENYCMRR4KI5IUNLH2Z3VGLMAAAAAAAAAAD5G3NQ";

struct Fixture {
    env: Env,
    vault: VaultClient<'static>,
    vault_address: Address,
    token: Address,
    admin: Address,
}

fn setup(initial_balance: i128) -> Fixture {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let issuer = Address::generate(&env);

    let sac = env.register_stellar_asset_contract_v2(issuer.clone());
    let token = sac.address();

    let vault_address = env.register(Vault, (admin.clone(),));
    let vault = VaultClient::new(&env, &vault_address);

    if initial_balance > 0 {
        StellarAssetClient::new(&env, &token).mint(&vault_address, &initial_balance);
    }

    Fixture {
        env,
        vault,
        vault_address,
        token,
        admin,
    }
}

#[test]
fn constructor_binds_admin() {
    let f = setup(0);
    assert_eq!(f.vault.admin(), f.admin);
}

#[test]
fn balance_reports_consolidated_total() {
    let f = setup(45_000_000);
    // Deposits for many customers land in one address; the vault sees the sum.
    assert_eq!(f.vault.balance(&f.token), 45_000_000);
}

#[test]
fn withdraw_moves_funds_to_plain_address() {
    let f = setup(1_000);
    let payee = Address::generate(&f.env);

    f.vault
        .withdraw(&f.token, &MuxedAddress::from(payee.clone()), &400);

    assert_eq!(f.vault.balance(&f.token), 600);
    assert_eq!(TokenClient::new(&f.env, &f.token).balance(&payee), 400);
}

#[test]
fn withdraw_accepts_a_muxed_contract_destination() {
    let f = setup(1_000);
    let to = MuxedAddress::from_str(&f.env, W_CUSTOMER_1001);

    // The mux id rides along; the funds settle at the base contract address.
    assert_eq!(to.id(), Some(1001));
    f.vault.withdraw(&f.token, &to, &250);

    assert_eq!(f.vault.balance(&f.token), 750);
    assert_eq!(
        TokenClient::new(&f.env, &f.token).balance(&to.address()),
        250
    );
}

#[test]
fn withdraw_rejects_non_positive_amounts() {
    let f = setup(1_000);
    let payee = MuxedAddress::from(Address::generate(&f.env));

    assert_eq!(
        f.vault.try_withdraw(&f.token, &payee, &0),
        Err(Ok(Error::InvalidAmount))
    );
    assert_eq!(
        f.vault.try_withdraw(&f.token, &payee, &-1),
        Err(Ok(Error::InvalidAmount))
    );
    assert_eq!(f.vault.balance(&f.token), 1_000);
}

#[test]
fn withdraw_rejects_overdraw() {
    let f = setup(100);
    let payee = MuxedAddress::from(Address::generate(&f.env));

    assert_eq!(
        f.vault.try_withdraw(&f.token, &payee, &101),
        Err(Ok(Error::InsufficientBalance))
    );
    assert_eq!(f.vault.balance(&f.token), 100);
}

#[test]
fn withdraw_requires_admin_authorisation() {
    let f = setup(1_000);
    let payee = MuxedAddress::from(Address::generate(&f.env));

    // Drop the blanket auth mock: nobody has authorised this call.
    f.env.set_auths(&[]);

    assert!(f.vault.try_withdraw(&f.token, &payee, &100).is_err());
    assert_eq!(f.vault.balance(&f.token), 1_000);
}

#[test]
fn set_admin_hands_over_control() {
    let f = setup(1_000);
    let new_admin = Address::generate(&f.env);

    f.vault.set_admin(&new_admin);

    assert_eq!(f.vault.admin(), new_admin);
    assert_ne!(f.vault.admin(), f.admin);
}

#[test]
fn vault_address_is_stable_across_customers() {
    let f = setup(0);
    // The whole premise: one address, regardless of how many customers exist.
    assert_eq!(f.vault.admin(), f.admin);
    assert_eq!(f.vault_address, f.vault.address);
}
