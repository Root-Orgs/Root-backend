//! Deposit addressing for Root.
//!
//! A merchant has exactly one on-chain vault contract (`C...`). Every customer
//! of that merchant is handed a **muxed contract address** (`W...`, CAP-84):
//! the vault's 32-byte contract id paired with a 64-bit customer id, encoded
//! into a single 69-character strkey.
//!
//! Funds sent to any customer's `W...` settle into the vault's token balance —
//! there is no per-customer account, no reserve, and nothing to sweep. The
//! Stellar Asset Contract reports which customer the payment was for in the
//! transfer event's `to_muxed_id` field, which is what [`attribute`] consumes.
//!
//! ```
//! # use root_mux::{VaultAddress, Attribution, attribute};
//! let vault = VaultAddress::parse(
//!     "CBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX55AF",
//! )?;
//!
//! let addr = vault.deposit_address(501);
//! assert!(addr.strkey.starts_with('W'));
//!
//! // What the ingest worker sees coming back off an event:
//! assert_eq!(
//!     attribute(&vault, &vault.to_strkey(), Some(501)),
//!     Some(Attribution::Customer(501)),
//! );
//! # Ok::<(), root_mux::MuxError>(())
//! ```

use std::fmt;

use serde::{Deserialize, Serialize};
use stellar_strkey::{Contract, MuxedContract};

/// Length of a CAP-84 muxed contract strkey (`W...`).
pub const MUXED_STRKEY_LEN: usize = 69;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MuxError {
    #[error("expected a contract address (C...), got: {0}")]
    InvalidContract(String),

    #[error("expected a muxed contract address (W...), got: {0}")]
    InvalidMuxed(String),

    #[error("muxed address belongs to vault {actual}, not {expected}")]
    VaultMismatch { expected: String, actual: String },
}

/// A merchant's vault: the single contract address every one of their
/// customers pays into.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct VaultAddress(Contract);

impl VaultAddress {
    /// Parse a vault contract address (`C...`).
    pub fn parse(strkey: &str) -> Result<Self, MuxError> {
        Contract::from_string(strkey)
            .map(Self)
            .map_err(|_| MuxError::InvalidContract(strkey.to_owned()))
    }

    /// The raw 32-byte contract id.
    pub fn contract_id(&self) -> [u8; 32] {
        self.0 .0
    }

    /// Canonical `C...` form.
    pub fn to_strkey(&self) -> String {
        self.0.to_string().as_str().to_owned()
    }

    /// Derive the deposit address for a customer.
    ///
    /// This is free and purely local — no network call, no on-chain account,
    /// no transaction. Handing out a million addresses costs a million
    /// integers.
    pub fn deposit_address(&self, customer_id: u64) -> DepositAddress {
        let strkey = MuxedContract {
            contract_id: self.contract_id(),
            id: customer_id,
        }
        .to_string()
        .as_str()
        .to_owned();

        DepositAddress {
            vault: *self,
            customer_id,
            strkey,
        }
    }

    /// Recover the vault and customer id from a `W...` address, checking that
    /// it really belongs to this vault.
    pub fn parse_deposit_address(&self, strkey: &str) -> Result<DepositAddress, MuxError> {
        let decoded = decode_deposit_address(strkey)?;
        if decoded.vault != *self {
            return Err(MuxError::VaultMismatch {
                expected: self.to_strkey(),
                actual: decoded.vault.to_strkey(),
            });
        }
        Ok(decoded)
    }
}

impl fmt::Display for VaultAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.to_strkey().as_str())
    }
}

impl fmt::Debug for VaultAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VaultAddress({})", self.to_strkey())
    }
}

/// A customer's deposit address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DepositAddress {
    pub vault: VaultAddress,
    pub customer_id: u64,
    /// The `W...` strkey handed to the customer.
    pub strkey: String,
}

/// Decode any `W...` address into its vault and customer id.
pub fn decode_deposit_address(strkey: &str) -> Result<DepositAddress, MuxError> {
    let muxed = MuxedContract::from_string(strkey)
        .map_err(|_| MuxError::InvalidMuxed(strkey.to_owned()))?;

    Ok(DepositAddress {
        vault: VaultAddress(Contract(muxed.contract_id)),
        customer_id: muxed.id,
        strkey: strkey.to_owned(),
    })
}

/// What a transfer into a vault should be credited to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "customer_id")]
pub enum Attribution {
    /// Paid to a customer's `W...` address — credit that customer.
    Customer(u64),
    /// Paid straight to the bare vault address with no mux id. This is a real
    /// and expected case: merchant top-ups, refunds returning to the vault,
    /// and anyone who pays the `C...` directly. It must never be silently
    /// dropped, and it must never be credited to a customer.
    VaultDirect,
}

/// Decide who a transfer belongs to, given what the SAC event reports.
///
/// `to` is the event's destination topic, which the host has **already
/// de-muxed** to the base address — so a payment to `W(vault, 7)` arrives here
/// as the vault's `C...` with `to_muxed_id = Some(7)`.
///
/// Returns `None` when the transfer is not for this vault at all.
pub fn attribute(vault: &VaultAddress, to: &str, to_muxed_id: Option<u64>) -> Option<Attribution> {
    let destination = VaultAddress::parse(to).ok()?;
    if destination != *vault {
        return None;
    }

    Some(match to_muxed_id {
        Some(customer_id) => Attribution::Customer(customer_id),
        None => Attribution::VaultDirect,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VAULT: &str = "CBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX55AF";
    const OTHER_VAULT: &str = "CA6EUBUDBJHXTMTJCPE7GDXBOAJTPRENYCMRR4KI5IUNLH2Z3VGLMYZZ";

    fn vault() -> VaultAddress {
        VaultAddress::parse(VAULT).unwrap()
    }

    #[test]
    fn derives_the_addresses_we_verified_on_testnet() {
        // These exact strings were paid to on Stellar testnet; treat them as
        // golden values so an encoding regression can't slip through.
        let v = vault();
        assert_eq!(
            v.deposit_address(501).strkey,
            "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAB6XCL6"
        );
        assert_eq!(
            v.deposit_address(502).strkey,
            "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAB62TY6"
        );
        assert_eq!(
            v.deposit_address(503).strkey,
            "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAB66DJ6"
        );
    }

    #[test]
    fn deposit_addresses_are_well_formed() {
        let v = vault();
        for id in [0, 1, 7, 501, u64::MAX] {
            let addr = v.deposit_address(id);
            assert!(addr.strkey.starts_with('W'), "id {id}");
            assert_eq!(addr.strkey.len(), MUXED_STRKEY_LEN, "id {id}");
            assert_eq!(addr.customer_id, id);
            assert_eq!(addr.vault, v);
        }
    }

    #[test]
    fn round_trips_across_the_whole_id_range() {
        let v = vault();
        for id in [0, 1, 42, 1_000_000, u64::MAX - 1, u64::MAX] {
            let decoded = decode_deposit_address(&v.deposit_address(id).strkey).unwrap();
            assert_eq!(decoded.customer_id, id);
            assert_eq!(decoded.vault.to_strkey(), VAULT);
        }
    }

    #[test]
    fn distinct_customers_get_distinct_addresses() {
        let v = vault();
        let ids = [0u64, 1, 2, 500, 501, u64::MAX];
        let addrs: Vec<_> = ids.iter().map(|i| v.deposit_address(*i).strkey).collect();
        let unique: std::collections::HashSet<_> = addrs.iter().collect();
        assert_eq!(unique.len(), ids.len());
    }

    #[test]
    fn every_deposit_address_reduces_to_one_vault() {
        // The entire premise of the product.
        let v = vault();
        for id in 0..1_000u64 {
            assert_eq!(decode_deposit_address(&v.deposit_address(id).strkey).unwrap().vault, v);
        }
    }

    #[test]
    fn rejects_a_contract_address_as_a_deposit_address() {
        assert_eq!(
            decode_deposit_address(VAULT),
            Err(MuxError::InvalidMuxed(VAULT.to_owned()))
        );
    }

    #[test]
    fn rejects_a_deposit_address_as_a_vault() {
        let w = vault().deposit_address(1).strkey;
        assert_eq!(VaultAddress::parse(&w), Err(MuxError::InvalidContract(w)));
    }

    #[test]
    fn rejects_junk() {
        for bad in ["", "not-an-address", "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG"] {
            assert!(VaultAddress::parse(bad).is_err(), "{bad}");
            assert!(decode_deposit_address(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn refuses_another_vaults_deposit_address() {
        let mine = vault();
        let theirs = VaultAddress::parse(OTHER_VAULT).unwrap().deposit_address(501);

        let err = mine.parse_deposit_address(&theirs.strkey).unwrap_err();
        assert_eq!(
            err,
            MuxError::VaultMismatch {
                expected: VAULT.to_owned(),
                actual: OTHER_VAULT.to_owned(),
            }
        );
    }

    #[test]
    fn accepts_its_own_deposit_address() {
        let v = vault();
        let addr = v.deposit_address(77);
        assert_eq!(v.parse_deposit_address(&addr.strkey).unwrap(), addr);
    }

    #[test]
    fn attributes_a_muxed_deposit_to_its_customer() {
        let v = vault();
        // The event reports the de-muxed vault address + the id.
        assert_eq!(
            attribute(&v, VAULT, Some(501)),
            Some(Attribution::Customer(501))
        );
    }

    #[test]
    fn attributes_an_unmuxed_payment_to_the_vault_itself() {
        // The case that breaks naive parsers: a transfer to the bare C...
        // address emits no to_muxed_id at all.
        assert_eq!(attribute(&vault(), VAULT, None), Some(Attribution::VaultDirect));
    }

    #[test]
    fn customer_zero_is_a_real_customer_not_a_missing_id() {
        // `Some(0)` and `None` must never collapse into the same thing.
        let v = vault();
        assert_eq!(attribute(&v, VAULT, Some(0)), Some(Attribution::Customer(0)));
        assert_ne!(attribute(&v, VAULT, Some(0)), attribute(&v, VAULT, None));
    }

    #[test]
    fn ignores_traffic_for_other_vaults() {
        let v = vault();
        assert_eq!(attribute(&v, OTHER_VAULT, Some(501)), None);
        assert_eq!(attribute(&v, OTHER_VAULT, None), None);
        assert_eq!(attribute(&v, "garbage", Some(1)), None);
    }
}
