//! Reading a vault's real on-chain balance.
//!
//! This is a **keyless** read: it fetches the Stellar Asset Contract's balance
//! ledger entry directly rather than simulating a contract call, so
//! reconciliation works on a deployment that has no `DEPLOYER_SECRET` and
//! never needs an account to sign or pay with.
//!
//! The SAC keeps balances in its own persistent storage under
//! `["Balance", <holder address>]`, with a struct carrying `amount`,
//! `authorized` and `clawback`.

use stellar_rpc_client::Client;
use stellar_xdr::{
    ContractDataDurability, ReadXdr, Hash, LedgerEntryData, LedgerKey, LedgerKeyContractData, ScAddress,
    ScSymbol, ScVal, ScVec,
};

use crate::DeployError;

type Result<T> = std::result::Result<T, DeployError>;

/// Reads chain state. Holds no key and signs nothing.
#[derive(Clone, Debug)]
pub struct ChainReader {
    url: String,
}

impl ChainReader {
    pub fn new(rpc_url: impl Into<String>) -> Self {
        Self { url: rpc_url.into() }
    }

    fn client(&self) -> Result<Client> {
        Client::new(&self.url).map_err(|e| DeployError::Rpc(e.to_string()))
    }

    /// Balance of `holder` in the asset contract `token`.
    ///
    /// Returns `Ok(0)` when no entry exists — an address that has never
    /// received the asset simply has no ledger entry, which is a zero balance
    /// rather than an error.
    pub async fn balance_of(&self, token: &str, holder: &str) -> Result<i128> {
        let token = parse_contract(token)?;
        let holder = parse_contract(holder)?;

        let key = LedgerKey::ContractData(LedgerKeyContractData {
            contract: ScAddress::Contract(token),
            key: ScVal::Vec(Some(
                ScVec(
                    vec![
                        ScVal::Symbol(ScSymbol(
                            "Balance"
                                .try_into()
                                .map_err(|_| DeployError::Xdr("balance symbol".into()))?,
                        )),
                        ScVal::Address(ScAddress::Contract(holder)),
                    ]
                    .try_into()
                    .map_err(|_| DeployError::Xdr("balance key vec".into()))?,
                )
                ,
            )),
            durability: ContractDataDurability::Persistent,
        });

        let response = self
            .client()?
            .get_ledger_entries(&[key])
            .await
            .map_err(|e| DeployError::Rpc(format!("getLedgerEntries: {e}")))?;

        let Some(entry) = response.entries.unwrap_or_default().into_iter().next() else {
            return Ok(0);
        };

        let data = LedgerEntryData::from_xdr_base64(&entry.xdr, stellar_xdr::Limits::none())
            .map_err(|e| DeployError::Xdr(format!("ledger entry: {e}")))?;

        let LedgerEntryData::ContractData(contract_data) = data else {
            return Err(DeployError::Xdr("entry was not contract data".into()));
        };

        amount_from(&contract_data.val)
    }
}

/// Pull `amount` out of the SAC's balance struct.
fn amount_from(value: &ScVal) -> Result<i128> {
    let ScVal::Map(Some(map)) = value else {
        return Err(DeployError::Xdr("balance value was not a map".into()));
    };

    for entry in map.iter() {
        if let ScVal::Symbol(name) = &entry.key {
            if name.to_utf8_string_lossy() == "amount" {
                return match &entry.val {
                    ScVal::I128(parts) => {
                        Ok(((parts.hi as i128) << 64) | parts.lo as i128)
                    }
                    other => Err(DeployError::Xdr(format!("amount was {other:?}"))),
                };
            }
        }
    }

    Err(DeployError::Xdr("balance struct had no amount".into()))
}

fn parse_contract(address: &str) -> Result<stellar_xdr::ContractId> {
    let parsed = stellar_strkey::Contract::from_string(address)
        .map_err(|_| DeployError::BadAdminAddress(address.to_owned()))?;
    Ok(stellar_xdr::ContractId(Hash(parsed.0)))
}
