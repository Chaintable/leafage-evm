pub mod configurable;
pub use tempo_primitives::transaction::ConfigurableAccountSignature as QuorumSignature;

use alloy::primitives::keccak256;
use revm::{
    context::TxEnv,
    context_interface::transaction::Transaction,
    primitives::{Address, Bytes, TxKind, B256, U256},
};

use crate::tempo::fee_payer::{SignedKeyAuthorization, TempoSignedAuthorization};

/// Non-zero replay context used by Tempo's official RPC simulation path.
pub const RPC_SIMULATION_UNIQUE_TX_IDENTIFIER: B256 =
    B256::new(*b"TEMPO_RPC_SIMULATION_MPP_CONTEXT");

/// A single call within a Tempo batch (AA tx `Vec<Call>`).
#[derive(Clone, Debug, Default)]
pub struct TempoCall {
    pub to: TxKind,
    pub value: U256,
    pub input: Bytes,
}

/// Signature type for AA gas estimation.
/// Ported from Tempo writer: `tempo_primitives::transaction::SignatureType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TempoSigType {
    #[default]
    Secp256k1,
    P256,
    WebAuthn,
    ConfigurableAccount,
}

impl TempoSigType {
    /// Parse a supported signature type, preserving the legacy case aliases.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "secp256k1" => Ok(Self::Secp256k1),
            "p256" => Ok(Self::P256),
            "webauthn" => Ok(Self::WebAuthn),
            "configurableaccount" => Ok(Self::ConfigurableAccount),
            _ => Err(format!("unsupported signature type: {s}")),
        }
    }
}

/// Call-scope cardinality summary used for AA gas estimation (TIP-1011, T3+).
///
/// `scopes`, `selectors`, `recipients` are the totals across the entire
/// `allowedCalls` list of a `KeyAuthorization`. `constrained_selectors` counts
/// just the selectors that carry a non-empty recipient list (those incur an
/// extra length-slot write).
///
/// `has_allowed_calls = false` means the authorization carries no `allowedCalls`
/// field at all (key is unrestricted). `has_allowed_calls = true && scopes == 0`
/// means an explicit empty list (deny-all).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScopeCounts {
    pub has_allowed_calls: bool,
    pub scopes: u32,
    pub selectors: u32,
    /// Number of target scopes that contain at least one selector rule.
    pub selector_sets: u32,
    pub constrained_selectors: u32,
    pub recipients: u32,
}

/// Key authorization gas info (lightweight).
#[derive(Clone, Debug, Default)]
pub struct TempoKeyAuthGas {
    /// Signature type on the key authorization.
    pub sig_type: TempoSigType,
    /// Number of spending limits.
    pub num_limits: u32,
    /// Call-scope cardinality (T3+). Zero on pre-T3 or for unrestricted keys.
    /// Currently populated by tx-envelope parsing once `KeyAuthorization`
    /// carries the `allowedCalls` field; parsers that don't yet supply it
    /// default to `ScopeCounts::default()`, which gives byte-accurate gas
    /// for AA tx that DON'T configure call scopes and under-estimates by
    /// `call_scope_storage_slots(...) * sstore + call_scope_extra_gas(...)`
    /// for AA tx that DO. See `key_auth_gas` in `api/exec.rs`.
    pub scope_counts: ScopeCounts,
    /// Whether the authorization carries a TIP-1053 witness, including zero.
    pub has_witness: bool,
    /// Whether this is a T6 admin-key authorization.
    pub is_admin: bool,
    /// Complete signed authorization for same-transaction state mutation.
    /// `None` preserves compatibility with the original gas-only RPC input.
    pub signed_authorization: Option<SignedKeyAuthorization>,
}

/// Per-authorization gas info with optional EIP-7702 delegation data.
#[derive(Clone, Debug, Default)]
pub struct TempoAuthGas {
    /// Full signed input; signature-derived fields take precedence over legacy hints.
    pub signed_authorization: Option<TempoSignedAuthorization>,
    /// Signature type of this authorization.
    pub sig_type: TempoSigType,
    /// Nonce (0 incurs TIP-1000 account creation cost).
    pub nonce: u64,
    /// Whether this authorization uses a Keychain signature (+3000 gas).
    pub is_keychain: bool,

    // --- EIP-7702 delegation (optional) ---

    /// Authority address (the EOA whose code gets delegated).
    pub authority: Option<Address>,
    /// Delegate address (the contract to set as delegation target).
    pub delegate: Option<Address>,
    /// Chain ID for the authorization.
    pub chain_id: Option<U256>,
}

/// Extended fields for Tempo transactions (type 0x76).
#[derive(Clone, Debug, Default)]
pub struct TempoTxFields {
    /// Multiple calls executed atomically.
    pub aa_calls: Vec<TempoCall>,
    /// 2D nonce key (0 = protocol nonce, non-zero = NonceManager).
    pub nonce_key: U256,

    // --- Gas estimation fields ---

    /// Signature type of the transaction signer.
    pub sig_type: TempoSigType,
    /// Checked stateless quorum for the outer sender or the delegated key.
    pub configurable_signature: Option<QuorumSignature>,
    /// Distinguishes a signed sponsor from the historical feePayer-only call hint.
    pub has_fee_payer_signature: bool,
    /// Whether this is a Keychain (access key) signature.
    pub is_keychain: bool,
    /// WebAuthn data size (for calldata gas). 0 = no WebAuthn data.
    pub webauthn_data_size: usize,
    /// Key authorization info (if present).
    pub key_auth: Option<TempoKeyAuthGas>,
    /// Tempo authorization list entries for gas calculation.
    pub auth_list: Vec<TempoAuthGas>,

    // --- Transaction-level fields ---

    /// Access key ID for keychain transactions. When present, sets transaction_key
    /// in AccountKeychain transient storage (slot 2) for spending limit enforcement.
    pub key_id: Option<Address>,
    /// Fee token override. When present, used instead of stored fee token preference
    /// for estimateGas gas cap calculation.
    pub fee_token: Option<Address>,
    /// Fee payer (sponsor) address. When present, sponsor's balance determines gas cap.
    pub fee_payer: Option<Address>,
    /// Earliest valid timestamp (seconds). Rejects if block_timestamp < valid_after.
    pub valid_after: Option<u64>,
    /// Latest valid timestamp (seconds). Rejects if block_timestamp >= valid_before.
    pub valid_before: Option<u64>,
}

/// Tempo transaction environment wrapping the standard [`TxEnv`].
///
/// For non-batch transactions `tempo_fields` is `None` and all behaviour
/// is identical to a plain `TxEnv`.
#[derive(Clone, Debug, Default)]
pub struct TempoTxEnv {
    pub base: TxEnv,
    /// Present only for type-0x76 batch transactions.
    pub tempo_fields: Option<TempoTxFields>,
    /// Fee token resolved from the transaction and pre-state before execution.
    ///
    /// This is populated during pre-execution so TIP-1060 accounting uses the
    /// same token even if an earlier AA call mutates FeeManager storage.
    pub resolved_fee_token: Option<Address>,
    /// Transaction hash used by pre-T1B expiring nonce replay protection.
    pub tx_hash: B256,
    /// Sender-scoped transaction identifier used by ChannelReserve.open().
    pub unique_tx_identifier: Option<B256>,
    /// Replay key for one entry in a stateful RPC simulation. Never used as the
    /// MPP open context or a persistent/cross-request transaction identity.
    pub stateful_simulation_replay_id: Option<B256>,
    /// Set for gas-estimation runs, which keep the block basefee (reth's
    /// estimate path does not use `prepare_call_env`).
    pub gas_estimation: bool,
    /// A T14 request carrying the all-zero `feePayerSignature` of a sponsor not chosen
    /// yet. Only gas estimation accepts it.
    pub pending_sponsor: Option<PendingSponsor>,
}

#[derive(Clone, Copy, Debug)]
pub struct PendingSponsor {
    /// The request set a gas limit, which also bounds the reserved sponsor access.
    pub explicit_gas: bool,
}

impl TempoTxEnv {
    /// Returns whether this transaction uses Tempo's AA envelope.
    pub(crate) fn is_aa(&self) -> bool {
        self.tempo_fields.is_some()
    }

    /// Returns the transaction-level fee-token override, if present.
    pub(crate) fn fee_token(&self) -> Option<Address> {
        self.tempo_fields
            .as_ref()
            .and_then(|fields| fields.fee_token)
    }

    /// Iterates over the calls represented by this transaction.
    pub(crate) fn calls(&self) -> impl Iterator<Item = (TxKind, &Bytes)> {
        let aa_calls = self
            .tempo_fields
            .iter()
            .flat_map(|fields| fields.aa_calls.iter())
            .map(|call| (call.to, &call.input));
        let base_call = self
            .tempo_fields
            .is_none()
            .then(|| (self.kind(), self.input()))
            .into_iter();
        aa_calls.chain(base_call)
    }

    /// Assigns a deterministic per-entry identifier for a stateful RPC batch.
    ///
    /// Stateful batches must distinguish nonce replay entries because their
    /// state is committed between calls. Keep the original transaction identity
    /// (the official MPP sentinel for RPC calls) unchanged, even for a one-entry
    /// batch. `index` is local to the request, not an on-chain transaction index.
    pub fn set_stateful_simulation_context(&mut self, block_hash: B256, index: u64) {
        const DOMAIN: &[u8] = b"leafage-tempo-stateful-simulation-v1";

        let mut preimage = Vec::with_capacity(DOMAIN.len() + 32 + 8 + 20);
        preimage.extend_from_slice(DOMAIN);
        preimage.extend_from_slice(block_hash.as_slice());
        preimage.extend_from_slice(&index.to_be_bytes());
        preimage.extend_from_slice(self.base.caller.as_slice());

        let identifier = keccak256(preimage);
        self.stateful_simulation_replay_id = Some(identifier);
    }
}

// ---------------------------------------------------------------------------
// revm Transaction trait – delegates everything to `self.base`
// ---------------------------------------------------------------------------

impl Transaction for TempoTxEnv {
    type AccessListItem<'a> = <TxEnv as Transaction>::AccessListItem<'a>;
    type Authorization<'a> = <TxEnv as Transaction>::Authorization<'a>;

    fn tx_type(&self) -> u8 {
        self.base.tx_type()
    }

    fn caller(&self) -> Address {
        self.base.caller()
    }

    fn gas_limit(&self) -> u64 {
        self.base.gas_limit()
    }

    fn value(&self) -> U256 {
        self.base.value()
    }

    fn input(&self) -> &Bytes {
        self.base.input()
    }

    fn nonce(&self) -> u64 {
        Transaction::nonce(&self.base)
    }

    fn kind(&self) -> TxKind {
        self.base.kind()
    }

    fn chain_id(&self) -> Option<u64> {
        self.base.chain_id()
    }

    fn gas_price(&self) -> u128 {
        self.base.gas_price()
    }

    fn access_list(&self) -> Option<impl Iterator<Item = Self::AccessListItem<'_>>> {
        self.base.access_list()
    }

    fn blob_versioned_hashes(&self) -> &[B256] {
        self.base.blob_versioned_hashes()
    }

    fn max_fee_per_blob_gas(&self) -> u128 {
        self.base.max_fee_per_blob_gas()
    }

    fn authorization_list_len(&self) -> usize {
        self.base.authorization_list_len()
    }

    fn authorization_list(&self) -> impl Iterator<Item = Self::Authorization<'_>> {
        self.base.authorization_list()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.base.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.base.max_priority_fee_per_gas()
    }

    fn effective_gas_price(&self, base_fee: u128) -> u128 {
        self.base.effective_gas_price(base_fee)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tempo_tx_env_default() {
        let tx = TempoTxEnv::default();
        assert!(tx.tempo_fields.is_none());
        assert_eq!(tx.tx_hash, B256::ZERO);
        assert!(tx.unique_tx_identifier.is_none());
        assert!(tx.stateful_simulation_replay_id.is_none());
        // TxEnv defaults gas_limit to TX_GAS_LIMIT_CAP (EIP-7825).
        assert!(tx.gas_limit() > 0);
    }

    #[test]
    fn test_tempo_tx_env_delegates() {
        let tx = TempoTxEnv {
            base: TxEnv {
                tx_type: 0x76,
                gas_limit: 1_000_000,
                ..Default::default()
            },
            tempo_fields: Some(TempoTxFields {
                aa_calls: vec![TempoCall {
                    to: TxKind::Create,
                    value: U256::from(42),
                    input: Bytes::new(),
                }],
                nonce_key: U256::ZERO,
                ..Default::default()
            }),
            resolved_fee_token: None,
            tx_hash: B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER),
            gas_estimation: false,
            pending_sponsor: None,
        };
        assert_eq!(tx.tx_type(), 0x76);
        assert_eq!(tx.gas_limit(), 1_000_000);
        assert_eq!(tx.tempo_fields.as_ref().unwrap().aa_calls.len(), 1);
    }

    #[test]
    fn stateful_simulation_context_is_stable_and_entry_scoped() {
        let block_hash = B256::repeat_byte(0x11);
        let caller = Address::repeat_byte(0x22);
        let mut first = TempoTxEnv::default();
        first.base.caller = caller;
        first.tx_hash = B256::repeat_byte(0x31);
        first.unique_tx_identifier = Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER);
        first.set_stateful_simulation_context(block_hash, 7);

        let mut same = TempoTxEnv::default();
        same.base.caller = caller;
        same.unique_tx_identifier = Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER);
        same.set_stateful_simulation_context(block_hash, 7);
        assert_eq!(
            same.stateful_simulation_replay_id,
            first.stateful_simulation_replay_id
        );
        assert_eq!(first.tx_hash, B256::repeat_byte(0x31));
        assert_eq!(
            first.unique_tx_identifier,
            Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER)
        );

        let mut next = TempoTxEnv::default();
        next.base.caller = caller;
        next.set_stateful_simulation_context(block_hash, 8);
        assert_ne!(
            next.stateful_simulation_replay_id,
            first.stateful_simulation_replay_id
        );

        let mut other_caller = TempoTxEnv::default();
        other_caller.base.caller = Address::repeat_byte(0x23);
        other_caller.set_stateful_simulation_context(block_hash, 7);
        assert_ne!(
            other_caller.stateful_simulation_replay_id,
            first.stateful_simulation_replay_id
        );
        assert_ne!(first.stateful_simulation_replay_id, Some(B256::ZERO));
    }
}
