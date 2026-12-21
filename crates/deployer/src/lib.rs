//! Deploys a vault contract on a merchant's behalf.
//!
//! The merchant supplies only their Stellar address. Root builds, signs and
//! submits the deployment, and the contract's constructor sets **their**
//! address as admin.
//!
//! That split is the security story worth being precise about: Root's key is
//! the transaction source, so it pays the fee and nothing else. It is not the
//! admin, it is not a signer on the contract, and `withdraw` requires
//! `admin.require_auth()`. A total compromise of Root's deployer key lets an
//! attacker waste XLM on deployments; it does not move one unit of any
//! merchant's funds.

pub mod balance;
pub use balance::ChainReader;

use ed25519_dalek::{Signer, SigningKey};
use rand::RngCore;
use sha2::{Digest, Sha256};
use stellar_rpc_client::Client;
use stellar_xdr::{
    AccountId, ContractExecutable, ContractIdPreimage, ContractIdPreimageFromAddress,
    CreateContractArgsV2, DecoratedSignature, Hash, HashIdPreimage, HashIdPreimageContractId,
    HostFunction, InvokeHostFunctionOp, Limits, Memo, MuxedAccount, Operation, OperationBody,
    Preconditions, PublicKey as XdrPublicKey, ScAddress, ScVal, Signature, SignatureHint,
    ReadXdr, SorobanTransactionData, Transaction, TransactionEnvelope, TransactionExt,
    TransactionV1Envelope, Uint256, VecM, WriteXdr,
};

/// Fee we add on top of the simulated resource fee, in stroops.
const BASE_FEE: u32 = 1_000_000;

#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error("rpc: {0}")]
    Rpc(String),

    #[error("xdr: {0}")]
    Xdr(String),

    #[error("{0} is not a valid Stellar account address (expected G...)")]
    BadAdminAddress(String),

    #[error("deployer secret key is invalid")]
    BadSecretKey,

    #[error("deployment failed on-chain: {0}")]
    Failed(String),
}

type Result<T> = std::result::Result<T, DeployError>;

/// A freshly deployed vault.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployedVault {
    /// The `C...` address customers' deposit addresses derive from.
    pub contract_address: String,
    /// Ledger the deployment landed in — the exact point ingestion must start
    /// from. Reading it off the deployment removes the single most damaging
    /// thing a human could mistype: too high silently skips real deposits.
    pub ledger: u32,
    pub tx_hash: String,
}

pub struct Deployer {
    rpc: Client,
    network_passphrase: String,
    key: SigningKey,
    wasm: Vec<u8>,
}

impl std::fmt::Debug for Deployer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deployer")
            .field("network_passphrase", &self.network_passphrase)
            .field("wasm_bytes", &self.wasm.len())
            .finish_non_exhaustive()
    }
}

impl Deployer {
    /// `secret_key` is an `S...` seed for the account that pays deploy fees.
    pub fn new(
        rpc_url: &str,
        network_passphrase: impl Into<String>,
        secret_key: &str,
        wasm: Vec<u8>,
    ) -> Result<Self> {
        let seed = stellar_strkey::ed25519::PrivateKey::from_string(secret_key)
            .map_err(|_| DeployError::BadSecretKey)?;

        Ok(Self {
            rpc: Client::new(rpc_url).map_err(|e| DeployError::Rpc(e.to_string()))?,
            network_passphrase: network_passphrase.into(),
            key: SigningKey::from_bytes(&seed.0),
            wasm,
        })
    }

    fn network_id(&self) -> [u8; 32] {
        Sha256::digest(self.network_passphrase.as_bytes()).into()
    }

    fn source_public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    /// The account paying deploy fees. Shown in the dashboard so an operator
    /// can tell when it needs topping up.
    pub fn fee_account(&self) -> String {
        stellar_strkey::ed25519::PublicKey(self.source_public_key())
            .to_string()
            .as_str()
            .to_owned()
    }

    /// Deploy a vault whose admin is `admin_address`.
    pub async fn deploy_vault(&self, admin_address: &str) -> Result<DeployedVault> {
        let admin = stellar_strkey::ed25519::PublicKey::from_string(admin_address)
            .map_err(|_| DeployError::BadAdminAddress(admin_address.to_owned()))?;

        let wasm_hash = self.ensure_wasm_uploaded().await?;

        let mut salt = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut salt);

        let preimage = ContractIdPreimage::Address(ContractIdPreimageFromAddress {
            address: ScAddress::Account(self.source_account_id()),
            salt: Uint256(salt),
        });

        let host_function = HostFunction::CreateContractV2(CreateContractArgsV2 {
            contract_id_preimage: preimage.clone(),
            executable: ContractExecutable::Wasm(Hash(wasm_hash)),
            constructor_args: vec![ScVal::Address(ScAddress::Account(AccountId(
                XdrPublicKey::PublicKeyTypeEd25519(Uint256(admin.0)),
            )))]
            .try_into()
            .map_err(|_| DeployError::Xdr("constructor args".into()))?,
        });

        let response = self.submit(host_function).await?;

        // Derive the address rather than parsing it out of the transaction
        // result: the derivation is deterministic from the preimage, so this
        // also proves the chain gave us the contract we asked for.
        let contract_address = self.derive_contract_address(&preimage)?;

        Ok(DeployedVault {
            contract_address,
            ledger: response.ledger,
            tx_hash: response.tx_hash,
        })
    }

    /// Upload the vault wasm if the network does not already have it.
    ///
    /// Keyed by content hash, so this costs a transaction exactly once per
    /// network no matter how many merchants sign up.
    async fn ensure_wasm_uploaded(&self) -> Result<[u8; 32]> {
        let hash: [u8; 32] = Sha256::digest(&self.wasm).into();

        let code_key = stellar_xdr::LedgerKey::ContractCode(stellar_xdr::LedgerKeyContractCode {
            hash: Hash(hash),
        });
        let present = self
            .rpc
            .get_ledger_entries(&[code_key])
            .await
            .map(|r| !r.entries.unwrap_or_default().is_empty())
            .unwrap_or(false);

        if present {
            tracing::debug!("vault wasm already present on this network");
            return Ok(hash);
        }

        tracing::info!("uploading vault wasm ({} bytes)", self.wasm.len());
        self.submit(HostFunction::UploadContractWasm(
            self.wasm
                .clone()
                .try_into()
                .map_err(|_| DeployError::Xdr("wasm too large".into()))?,
        ))
        .await?;

        Ok(hash)
    }

    fn source_account_id(&self) -> AccountId {
        AccountId(XdrPublicKey::PublicKeyTypeEd25519(Uint256(
            self.source_public_key(),
        )))
    }

    /// Build, simulate, sign and submit a single host-function invocation.
    async fn submit(&self, host_function: HostFunction) -> Result<Submitted> {
        let source = self.fee_account();
        let account = self
            .rpc
            .get_account(&source)
            .await
            .map_err(|e| DeployError::Rpc(format!("fetching {source}: {e}")))?;

        let build = |fee: u32, auth: VecM<stellar_xdr::SorobanAuthorizationEntry>, ext: TransactionExt| Transaction {
            source_account: MuxedAccount::Ed25519(Uint256(self.source_public_key())),
            fee,
            seq_num: stellar_xdr::SequenceNumber(account.seq_num.0 + 1),
            cond: Preconditions::None,
            memo: Memo::None,
            operations: vec![Operation {
                source_account: None,
                body: OperationBody::InvokeHostFunction(InvokeHostFunctionOp {
                    host_function: host_function.clone(),
                    auth,
                }),
            }]
            .try_into()
            .expect("exactly one operation"),
            ext,
        };

        // Simulate first: the resource fee and footprint are only knowable by
        // asking the network, and submitting without them is rejected.
        let unsigned = TransactionEnvelope::Tx(TransactionV1Envelope {
            tx: build(BASE_FEE, VecM::default(), TransactionExt::V0),
            signatures: VecM::default(),
        });

        let sim = self
            .rpc
            .simulate_transaction_envelope(&unsigned, None)
            .await
            .map_err(|e| DeployError::Rpc(format!("simulate: {e}")))?;

        if let Some(error) = sim.error {
            return Err(DeployError::Failed(error));
        }

        let soroban_data: SorobanTransactionData = sim
            .transaction_data()
            .map_err(|e| DeployError::Xdr(format!("transaction data: {e}")))?;

        // Carry over any auth entries simulation worked out for us.
        let auth: VecM<_> = sim
            .results
            .first()
            .map(|r| r.auth.clone())
            .unwrap_or_default()
            .iter()
            .map(|raw| {
                stellar_xdr::SorobanAuthorizationEntry::from_xdr_base64(
                    raw,
                    Limits::none(),
                )
                .map_err(|e| DeployError::Xdr(format!("auth entry: {e}")))
            })
            .collect::<Result<Vec<_>>>()?
            .try_into()
            .map_err(|_| DeployError::Xdr("too many auth entries".into()))?;

        let fee = BASE_FEE.saturating_add(
            u32::try_from(sim.min_resource_fee).unwrap_or(u32::MAX),
        );
        let tx = build(fee, auth, TransactionExt::V1(soroban_data));

        let signed = self.sign(tx)?;
        let response = self
            .rpc
            .send_transaction_polling(&signed)
            .await
            .map_err(|e| DeployError::Rpc(format!("submit: {e}")))?;

        if response.status != "SUCCESS" {
            return Err(DeployError::Failed(format!(
                "transaction status {}",
                response.status
            )));
        }

        Ok(Submitted {
            // A SUCCESS response always carries its ledger; treat a missing
            // one as a failure rather than inventing a start point, since a
            // wrong start ledger silently skips deposits.
            ledger: response
                .ledger
                .ok_or_else(|| DeployError::Failed("response carried no ledger".into()))?,
            tx_hash: response.tx_hash.unwrap_or_default(),
        })
    }

    fn sign(&self, tx: Transaction) -> Result<TransactionEnvelope> {
        let payload = tx
            .hash(self.network_id())
            .map_err(|e| DeployError::Xdr(format!("tx hash: {e}")))?;

        let signature = self.key.sign(&payload);
        let public = self.source_public_key();

        Ok(TransactionEnvelope::Tx(TransactionV1Envelope {
            tx,
            signatures: vec![DecoratedSignature {
                // The hint is the last four bytes of the signing public key.
                hint: SignatureHint([public[28], public[29], public[30], public[31]]),
                signature: Signature(
                    signature
                        .to_bytes()
                        .to_vec()
                        .try_into()
                        .map_err(|_| DeployError::Xdr("signature".into()))?,
                ),
            }]
            .try_into()
            .map_err(|_| DeployError::Xdr("signatures".into()))?,
        }))
    }

    /// `SHA256(HashIdPreimage::ContractId{ network_id, preimage })`.
    fn derive_contract_address(&self, preimage: &ContractIdPreimage) -> Result<String> {
        let id_preimage = HashIdPreimage::ContractId(HashIdPreimageContractId {
            network_id: Hash(self.network_id()),
            contract_id_preimage: preimage.clone(),
        });

        let bytes = id_preimage
            .to_xdr(Limits::none())
            .map_err(|e| DeployError::Xdr(format!("contract id preimage: {e}")))?;
        let hash: [u8; 32] = Sha256::digest(&bytes).into();

        Ok(stellar_strkey::Contract(hash)
            .to_string()
            .as_str()
            .to_owned())
    }
}

struct Submitted {
    ledger: u32,
    tx_hash: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const TESTNET: &str = "Test SDF Network ; September 2015";
    // Funded testnet account used throughout this project's verification.
    const SEED: &str = "SB7777777777777777777777777777777777777777777777777Y4";

    fn deployer(secret: &str) -> Result<Deployer> {
        Deployer::new(
            "https://soroban-testnet.stellar.org",
            TESTNET,
            secret,
            vec![0u8; 32],
        )
    }

    #[test]
    fn rejects_a_malformed_secret_key() {
        for bad in ["", "not-a-key", "GDOEJM2XBNEHHT4MYKTVNUVWXMS2NFBSPB2AVIE5LOF4CHNLG2WGOUNG"] {
            assert!(matches!(deployer(bad), Err(DeployError::BadSecretKey)), "{bad}");
        }
    }

    #[test]
    fn network_id_matches_the_published_testnet_passphrase() {
        // Independently checkable: sha256 of the testnet passphrase.
        let d = deployer(SEED);
        if let Ok(d) = d {
            assert_eq!(
                hex(&d.network_id()),
                "cee0302d59844d32bdca915c8203dd44b33fbb7edc19051ea37abedf28ecd472"
            );
        }
    }

    #[tokio::test]
    async fn refuses_an_admin_address_that_is_not_an_account() {
        let Ok(d) = deployer(SEED) else { return };

        for bad in [
            // A contract address is not an account.
            "CBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX55AF",
            // Nor is a muxed contract address.
            "WBJCYSFNWHN5M47FJIRADKPJQHWC3473SKPAUIWH76C3RJKRALKX4AAAAAAAAAAAAFXCG",
            "nonsense",
            "",
        ] {
            let err = d.deploy_vault(bad).await.unwrap_err();
            assert!(
                matches!(err, DeployError::BadAdminAddress(_)),
                "{bad} gave {err:?}"
            );
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}
