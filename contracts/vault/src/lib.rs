#![no_std]
//! Root deposit vault.
//!
//! One contract address serves every customer of a merchant. Each customer is
//! handed a CAP-84 muxed contract address (`W...`) built from this contract's id
//! plus their 64-bit customer id. Funds sent to any of those addresses settle
//! into *this* contract's token balance, and the SAC emits the customer id in
//! the transfer event's `to_muxed_id` field.
//!
//! Note what this contract deliberately does **not** do: a transfer to
//! `W(this_contract, id)` never invokes this contract. The SAC moves a balance
//! entry and emits an event; there is no receive hook to run. Per-customer
//! accounting is therefore reconstructed off-chain from those events, which is
//! exactly the model CAP-84 describes. On-chain, this contract's job is
//! custody and authorised withdrawal.

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, token, Address, Env, MuxedAddress,
};

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// Withdrawal amount was zero or negative.
    InvalidAmount = 1,
    /// Vault holds less of this token than the requested amount.
    InsufficientBalance = 2,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
}

#[contract]
pub struct Vault;

#[contractimpl]
impl Vault {
    /// Bind the vault to the merchant that controls withdrawals.
    pub fn __constructor(env: Env, admin: Address) {
        env.storage().instance().set(&DataKey::Admin, &admin);
    }

    /// The merchant authorised to move funds out of this vault.
    pub fn admin(env: Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .expect("vault not constructed")
    }

    /// Hand control of the vault to a new merchant address.
    pub fn set_admin(env: Env, new_admin: Address) {
        let admin = Self::admin(env.clone());
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &new_admin);
    }

    /// This vault's balance of `token` — the consolidated total across every
    /// customer deposit address derived from it.
    pub fn balance(env: Env, token: Address) -> i128 {
        token::TokenClient::new(&env, &token).balance(&env.current_contract_address())
    }

    /// Move `amount` of `token` out of the vault.
    ///
    /// `to` is a [`MuxedAddress`], so a merchant can settle straight to a
    /// muxed destination (`M...`/`W...`) — e.g. an exchange account that
    /// attributes incoming funds by mux id — without an intermediate hop.
    pub fn withdraw(
        env: Env,
        token: Address,
        to: MuxedAddress,
        amount: i128,
    ) -> Result<(), Error> {
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }

        let admin = Self::admin(env.clone());
        admin.require_auth();

        let client = token::TokenClient::new(&env, &token);
        let vault = env.current_contract_address();
        if client.balance(&vault) < amount {
            return Err(Error::InsufficientBalance);
        }

        client.transfer(&vault, &to, &amount);
        Ok(())
    }
}

#[cfg(test)]
mod test;
