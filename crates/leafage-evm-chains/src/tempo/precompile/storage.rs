//! EVM storage abstraction layer for Tempo precompile contracts (leafage-evm adaptation).
//!
//! Provides:
//! - [`PrecompileStorageProvider`] trait -- low-level storage operations
//! - [`LeafageStorageProvider`] -- production implementation backed by evm2's live state
//! - [`StorageCtx`] -- thread-local accessor using `scoped-tls`
//! - [`CheckpointGuard`] -- RAII guard for atomic state mutation batching

use alloy::primitives::{keccak256, Address, Log, LogData, B256, U256};
use evm2::{
    bytecode::Bytecode,
    evm::{SLoad, SStore},
    interpreter::{
        gas::{KECCAK256, KECCAK256WORD, LOG},
        GasTracker,
    },
    version::{GasId, GasParams},
    AccountInfo, Evm, EvmFeatures, EvmTypes, LoadError,
};

use scoped_tls::scoped_thread_local;
use std::cell::RefCell;

use super::error::{Result, TempoPrecompileError};
use crate::tempo::hardfork::TempoHardfork;
use crate::tempo::precompile::storage_credits::{
    account_storage_write, AccountingError, StorageCreditsBackend,
};

pub use evm2::evm::StateCheckpoint;

// ---------------------------------------------------------------------------
// PrecompileStorageProvider trait
// ---------------------------------------------------------------------------

/// Registration pays for the write in intrinsic gas; updates and migrations charge here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigCommitmentWriteGas {
    Intrinsic,
    Precompile,
}

/// Low-level storage provider for interacting with the EVM.
///
/// Mirrors the Tempo `PrecompileStorageProvider` trait with identical method
/// signatures so that downstream precompile code can be ported with minimal changes.
pub trait PrecompileStorageProvider {
    fn warm_caller_code_matches(&mut self, address: Address, hash: B256) -> Result<bool> {
        let mut matches = false;
        self.with_account_info(address, &mut |info| matches = info.code_hash == hash)?;
        Ok(matches)
    }

    /// The T14 configuration commitment of `address`, without gas.
    fn config_commitment(&mut self, _: Address) -> Result<B256> {
        Err(TempoPrecompileError::Fatal(
            "commitment read requires an execution journal".into(),
        ))
    }

    fn set_config_commitment(
        &mut self,
        _: Address,
        _: B256,
        _: ConfigCommitmentWriteGas,
    ) -> Result<()> {
        Err(TempoPrecompileError::Fatal(
            "commitment write requires an execution journal".into(),
        ))
    }

    /// Returns the chain ID.
    fn chain_id(&self) -> u64;

    /// Returns the current block timestamp.
    fn timestamp(&self) -> U256;

    /// Returns the current block beneficiary (coinbase).
    fn beneficiary(&self) -> Address;

    /// Returns the current block number.
    fn block_number(&self) -> u64;

    /// Sets the bytecode at the given address.
    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()>;

    /// Executes a closure with access to the account info for the given address.
    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()>;

    /// Performs an SLOAD operation (persistent storage read).
    fn sload(&mut self, address: Address, key: U256) -> Result<U256>;

    /// Performs a TLOAD operation (transient storage read).
    fn tload(&mut self, address: Address, key: U256) -> Result<U256>;

    /// Performs an SSTORE operation (persistent storage write).
    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()>;

    /// Performs a TSTORE operation (transient storage write).
    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()>;

    /// Emits an event from the given contract address.
    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()>;

    /// Deducts gas from the remaining gas and returns an error if insufficient.
    fn deduct_gas(&mut self, gas: u64) -> Result<()>;

    /// Add refund to the refund gas counter.
    fn refund_gas(&mut self, gas: i64);

    /// Returns the gas used so far.
    fn gas_used(&self) -> u64;

    /// Returns the gas refunded so far.
    fn gas_refunded(&self) -> i64;

    /// Returns the currently active hardfork.
    fn spec(&self) -> TempoHardfork;

    /// Returns whether the current call context is static.
    fn is_static(&self) -> bool;

    /// Enables or disables all TIP-1060 accounting for subsequent storage writes.
    fn set_tip1060_storage_credits(&mut self, _enabled: bool) {}

    /// Enables or disables minting credits on clears while retaining creation accounting.
    fn set_tip1060_storage_credit_minting(&mut self, _enabled: bool) {}

    /// Creates a new state checkpoint.
    fn checkpoint(&mut self) -> StateCheckpoint;

    /// Commits all state changes since the given checkpoint.
    fn checkpoint_commit(&mut self, checkpoint: StateCheckpoint);

    /// Reverts all state changes back to the given checkpoint.
    fn checkpoint_revert(&mut self, checkpoint: StateCheckpoint);

    /// Computes keccak256 and charges the appropriate gas.
    fn keccak256(&mut self, data: &[u8]) -> Result<B256> {
        let num_words =
            u64::try_from(data.len().div_ceil(32)).map_err(|_| TempoPrecompileError::OutOfGas)?;
        let price = u64::from(KECCAK256WORD)
            .checked_mul(num_words)
            .and_then(|w: u64| w.checked_add(u64::from(KECCAK256)))
            .ok_or(TempoPrecompileError::OutOfGas)?;
        self.deduct_gas(price)?;
        Ok(keccak256(data))
    }

    /// Recovers the signer address from an ECDSA signature and charges ecrecover gas.
    ///
    /// As per [TIP-1004], only `v` values of `27` or `28` are accepted (no `0`/`1` normalization).
    /// Returns `Ok(None)` on invalid signatures; callers map to domain-specific errors.
    ///
    /// [TIP-1004]: <https://github.com/tempoxyz/tempo/blob/main/tips/tip-1004.md#signature-validation>
    fn recover_signer(&mut self, digest: B256, v: u8, r: B256, s: B256) -> Result<Option<Address>> {
        use super::ECRECOVER_GAS;
        self.deduct_gas(ECRECOVER_GAS)?;

        if v != 27 && v != 28 {
            return Ok(None);
        }

        // Same as official: alloy's `recover_signer` rejects high-s (EIP-2) signatures.
        let parity = v == 28;
        let sig = alloy::primitives::Signature::from_scalars_and_parity(r, s, parity);
        let recovered = alloy::consensus::crypto::secp256k1::recover_signer(&sig, digest);

        Ok(recovered.ok().filter(|addr| !addr.is_zero()))
    }
}

/// Storage operations for a given (contract) address.
///
/// Abstracts over persistent storage (SLOAD/SSTORE) and transient storage (TLOAD/TSTORE).
pub trait StorageOps {
    /// Stores a value at the provided slot.
    fn store(&mut self, slot: U256, value: U256) -> Result<()>;
    /// Loads a value from the provided slot.
    fn load(&self, slot: U256) -> Result<U256>;
}

/// Read-only `StorageOps` adapter bound to a specific contract address.
///
/// Wraps the thread-local `StorageCtx` so that `Storable::load` /
/// `Set::load` / `Vec::load` can be called with a manually-computed slot
/// against a known contract address. The typed `Slot`/`Mapping` handlers
/// already provide this via their own `StorageOps` impl, but those carry a
/// fixed base slot — the reader is for traversal paths (e.g. CallScope
/// nested `Set<Address>` reads in `account_keychain`) that compute slots
/// outside the handler hierarchy.
///
/// Writes intentionally fail: write paths must go through typed handlers so
/// that gas accounting and packed-slot semantics stay correct.
pub struct ContractStorageReader {
    address: Address,
}

impl ContractStorageReader {
    /// Create a reader bound to `address`.
    #[inline]
    pub const fn new(address: Address) -> Self {
        Self { address }
    }
}

impl StorageOps for ContractStorageReader {
    #[inline]
    fn load(&self, slot: U256) -> Result<U256> {
        StorageCtx.sload(self.address, slot)
    }

    fn store(&mut self, _slot: U256, _value: U256) -> Result<()> {
        Err(TempoPrecompileError::Fatal(
            "ContractStorageReader is read-only; use Slot/Mapping handler for writes".into(),
        ))
    }
}

/// Trait providing access to a contract's address and storage context.
///
/// Automatically implemented by individual precompile contract types.
pub trait ContractStorage {
    /// Contract address.
    fn address(&self) -> Address;

    /// Contract storage accessor.
    fn storage(&self) -> &StorageCtx;

    /// Contract storage mutable accessor.
    fn storage_mut(&mut self) -> &mut StorageCtx;

    /// Returns true if the contract has been initialized (has bytecode deployed).
    fn is_initialized(&self) -> Result<bool> {
        self.storage()
            .with_account_info(self.address(), |info| Ok(!info.is_empty_code_hash()))
    }
}

// ---------------------------------------------------------------------------
// LeafageStorageProvider (adapted from EvmPrecompileStorageProvider)
// ---------------------------------------------------------------------------

/// The gas tracker a provider charges: a precompile frame's, or its own.
enum ProviderGas<'gas> {
    Borrowed(&'gas mut GasTracker),
    Owned(GasTracker),
}

impl std::ops::Deref for ProviderGas<'_> {
    type Target = GasTracker;

    fn deref(&self) -> &GasTracker {
        match self {
            Self::Borrowed(gas) => gas,
            Self::Owned(gas) => gas,
        }
    }
}

impl std::ops::DerefMut for ProviderGas<'_> {
    fn deref_mut(&mut self) -> &mut GasTracker {
        match self {
            Self::Borrowed(gas) => gas,
            Self::Owned(gas) => gas,
        }
    }
}

/// Production [`PrecompileStorageProvider`] backed by evm2's live transaction state.
///
/// Adapted from Tempo's `EvmPrecompileStorageProvider`. Gas is charged to the
/// precompile frame's [`GasTracker`], with the gas parameters of the EVM version.
pub struct LeafageStorageProvider<'evm, 'gas, 'db, T: EvmTypes> {
    evm: &'evm mut Evm<'db, T>,
    gas: ProviderGas<'gas>,
    gas_params: GasParams,
    chain_id: u64,
    spec: TempoHardfork,
    is_static: bool,
    tip1060_storage_credits_enabled: bool,
    tip1060_storage_credit_minting_enabled: bool,
}

impl<'evm, 'gas, 'db, T: EvmTypes> LeafageStorageProvider<'evm, 'gas, 'db, T> {
    /// Creates a storage provider charging a precompile frame's gas tracker.
    pub fn new(
        evm: &'evm mut Evm<'db, T>,
        gas: &'gas mut GasTracker,
        spec: TempoHardfork,
        is_static: bool,
    ) -> Self {
        Self::with_gas(evm, ProviderGas::Borrowed(gas), spec, is_static)
    }

    /// Creates a non-static storage provider with the maximum gas limit.
    pub fn new_max_gas(evm: &'evm mut Evm<'db, T>, spec: TempoHardfork) -> Self {
        Self::with_gas(
            evm,
            ProviderGas::Owned(GasTracker::new(u64::MAX)),
            spec,
            false,
        )
    }

    /// Charges gas with `gas_params` instead of the EVM version's.
    pub fn set_gas_params(&mut self, gas_params: GasParams) {
        self.gas_params = gas_params;
    }

    fn with_gas(
        evm: &'evm mut Evm<'db, T>,
        gas: ProviderGas<'gas>,
        spec: TempoHardfork,
        is_static: bool,
    ) -> Self {
        let version = evm.version();
        Self {
            gas_params: version.gas_params,
            chain_id: version.chain_id,
            evm,
            gas,
            spec,
            is_static,
            tip1060_storage_credits_enabled: spec.is_t7(),
            tip1060_storage_credit_minting_enabled: true,
        }
    }

    /// Performs a raw journaled SLOAD without metering gas.
    fn sload_journal(
        &mut self,
        address: Address,
        key: U256,
        skip_cold_load: bool,
    ) -> core::result::Result<SLoad, LoadError> {
        let eip2929 = self.evm.feature(EvmFeatures::EIP2929);
        let mut account = self.evm.state_mut().account_with_skip(&address, false)?;
        account.warm();
        let storage = account.storage();
        let (slot, is_cold) = if eip2929 {
            storage.into_slot_with_skip_and_warm(key, skip_cold_load)?
        } else {
            (storage.into_slot_with_skip(key, skip_cold_load)?, false)
        };
        Ok(SLoad {
            value: slot.current(),
            is_cold,
            _non_exhaustive: (),
        })
    }

    /// Performs a raw journaled SSTORE without metering gas.
    fn sstore_journal(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
        skip_cold_load: bool,
    ) -> core::result::Result<SStore, LoadError> {
        let eip2929 = self.evm.feature(EvmFeatures::EIP2929);
        let mut account = self.evm.state_mut().account_with_skip(&address, false)?;
        account.warm();
        let storage = account.storage();
        let (mut slot, is_cold) = if eip2929 {
            storage.into_slot_with_skip_and_warm(key, skip_cold_load)?
        } else {
            (storage.into_slot_with_skip(key, skip_cold_load)?, false)
        };
        let (original_value, present_value) = slot.write(value);
        Ok(SStore {
            original_value,
            present_value,
            new_value: value,
            is_cold,
            _non_exhaustive: (),
        })
    }

    /// Loads `address` with its code, warming it; returns its info and whether it was cold.
    fn load_account_code(&mut self, address: Address) -> Result<(AccountInfo, bool)> {
        let eip2929 = self.evm.feature(EvmFeatures::EIP2929);
        let mut account = self.evm.state_mut().account(&address)?;
        let is_cold = account.warm() && eip2929;
        let code = account.load_code()?;
        let mut info = account.get().cloned().unwrap_or_default();
        info.code = Some(code);
        Ok((info, is_cold))
    }
}

fn load_error(error: LoadError) -> TempoPrecompileError {
    match error {
        LoadError::Database(error) => TempoPrecompileError::Fatal(error.to_string()),
        LoadError::ColdLoadSkipped => TempoPrecompileError::OutOfGas,
    }
}

impl<T: EvmTypes> PrecompileStorageProvider for LeafageStorageProvider<'_, '_, '_, T> {
    fn warm_caller_code_matches(&mut self, address: Address, hash: B256) -> Result<bool> {
        Ok(self.load_account_code(address)?.0.code_hash == hash)
    }

    fn config_commitment(&mut self, address: Address) -> Result<B256> {
        Ok(crate::tempo::commitment::read(self.evm, address)?)
    }

    fn set_config_commitment(
        &mut self,
        address: Address,
        value: B256,
        gas: ConfigCommitmentWriteGas,
    ) -> Result<()> {
        if !self.spec.is_t14() || self.is_static || value.is_zero() {
            return Err(TempoPrecompileError::Fatal(
                "invalid commitment write".into(),
            ));
        }
        const UPDATE_GAS: u64 = 5_000;
        if gas == ConfigCommitmentWriteGas::Precompile {
            self.deduct_gas(UPDATE_GAS)?;
        }
        let previous = self.config_commitment(address)?;
        if previous.is_zero() {
            if gas == ConfigCommitmentWriteGas::Precompile {
                let empty = self.load_account_code(address)?.0.is_empty();
                let creation = self.gas_params.get(GasId::NewAccountCost);
                self.deduct_gas(creation.saturating_sub(UPDATE_GAS))?;
                if empty {
                    self.deduct_gas(creation)?;
                }
            }
            self.evm
                .state_mut()
                .account(&address)?
                .set_code_slow(Bytecode::new_legacy(
                    super::configurable_account::CONFIGURABLE_ACCOUNT_CODE,
                ));
        } else if gas == ConfigCommitmentWriteGas::Intrinsic {
            return Err(TempoPrecompileError::Fatal(
                "commitment already registered".into(),
            ));
        }
        Ok(crate::tempo::commitment::write(self.evm, address, value)?)
    }

    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn timestamp(&self) -> U256 {
        self.evm.block().timestamp
    }

    fn beneficiary(&self) -> Address {
        self.evm.block().beneficiary
    }

    fn block_number(&self) -> u64 {
        self.evm.block().number.saturating_to::<u64>()
    }

    #[inline]
    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        // Gas: code-deposit cost per byte * code length (hardfork-aware).
        let deposit_cost = self
            .gas_params
            .get(GasId::CodeDepositCost)
            .saturating_mul(code.len() as u64);
        self.deduct_gas(deposit_cost)?;

        let mut account = self.evm.state_mut().account(&address)?;
        account.warm();
        account.set_code_slow(code);
        Ok(())
    }

    #[inline]
    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        let (info, is_cold) = self.load_account_code(address)?;

        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;

        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&info);
        Ok(())
    }

    #[inline]
    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        // Gas: WARM_STORAGE_READ_COST + cold storage additional cost if cold.
        // T4+: the warm cost is charged first, and a cold load the remaining gas
        // cannot pay is not read (writer: storage/evm.rs `sload_inner`).
        let skip_cold_load = if self.spec.is_t4() {
            self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
            self.gas.remaining() < self.gas_params.get(GasId::ColdStorageAdditionalCost)
        } else {
            false
        };
        let result = self
            .sload_journal(address, key, skip_cold_load)
            .map_err(load_error)?;

        if !self.spec.is_t4() {
            self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        }

        if result.is_cold {
            self.deduct_gas(self.gas_params.get(GasId::ColdStorageAdditionalCost))?;
        }

        Ok(result.value)
    }

    #[inline]
    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        Ok(self.evm.state_mut().tload(&address, &key))
    }

    #[inline]
    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        // T12+: EIP-2200 sentry. SSTORE fails if the frame only has the call stipend
        // remaining (writer: storage/evm.rs `sstore_inner`).
        if self.spec.is_t12() && self.gas.remaining() <= self.gas_params.get(GasId::CallStipend) {
            return Err(TempoPrecompileError::OutOfGas);
        }
        // T4+: the static cost is charged first, and a cold load the remaining gas
        // cannot pay is not read (writer: storage/evm.rs `sstore_inner`).
        let skip_cold_load = if self.spec.is_t4() {
            self.deduct_gas(self.gas_params.get(GasId::SstoreStatic))?;
            self.gas.remaining() < self.gas_params.get(GasId::ColdStorageAdditionalCost)
        } else {
            false
        };
        let result = self
            .sstore_journal(address, key, value, skip_cold_load)
            .map_err(load_error)?;
        if !self.spec.is_t4() {
            self.deduct_gas(self.gas_params.get(GasId::SstoreStatic))?;
        }
        if self.tip1060_storage_credits_enabled {
            account_storage_write(self, address, Some(key), &result).map_err(
                |error| match error {
                    AccountingError::OutOfGas => TempoPrecompileError::OutOfGas,
                    AccountingError::Fatal => {
                        TempoPrecompileError::Fatal("storage credit accounting failed".into())
                    }
                },
            )?;
        }

        // Dynamic gas (handles all EIP-2200 cases, cold access included)
        let dynamic_gas = self.gas_params.sstore_dynamic_gas(true, &result);
        self.deduct_gas(dynamic_gas)?;

        // Refund gas
        let refund = self.gas_params.sstore_refund(true, &result);
        self.refund_gas(refund);

        Ok(())
    }

    #[inline]
    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        self.deduct_gas(self.gas_params.get(GasId::WarmStorageReadCost))?;
        self.evm.state_mut().tstore(&address, &key, &value);
        Ok(())
    }

    #[inline]
    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        let gas = u64::from(LOG).saturating_add(
            self.gas_params
                .log_cost(event.topics().len() as u8, event.data.len()),
        );
        self.deduct_gas(gas)?;

        self.evm.log(Log {
            address,
            data: event,
        });

        Ok(())
    }

    #[inline]
    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        self.gas
            .try_spend(gas)
            .map_err(|_| TempoPrecompileError::OutOfGas)
    }

    /// Like the writer, only a T4+ precompile call surfaces its SSTORE refund.
    #[inline]
    fn refund_gas(&mut self, gas: i64) {
        if self.spec.is_t4() {
            self.gas.record_refund(gas);
        }
    }

    #[inline]
    fn gas_used(&self) -> u64 {
        self.gas.spent()
    }

    #[inline]
    fn gas_refunded(&self) -> i64 {
        self.gas.refunded()
    }

    #[inline]
    fn spec(&self) -> TempoHardfork {
        self.spec
    }

    #[inline]
    fn is_static(&self) -> bool {
        self.is_static
    }

    fn set_tip1060_storage_credits(&mut self, enabled: bool) {
        self.tip1060_storage_credits_enabled = enabled && self.spec.is_t7();
    }

    fn set_tip1060_storage_credit_minting(&mut self, enabled: bool) {
        self.tip1060_storage_credit_minting_enabled = enabled;
    }

    #[inline]
    fn checkpoint(&mut self) -> StateCheckpoint {
        self.evm.state_mut().checkpoint()
    }

    #[inline]
    fn checkpoint_commit(&mut self, _checkpoint: StateCheckpoint) {}

    #[inline]
    fn checkpoint_revert(&mut self, checkpoint: StateCheckpoint) {
        let features = self.evm.version().features;
        self.evm.state_mut().rollback(checkpoint, features);
    }
}

impl<T: EvmTypes> StorageCreditsBackend for LeafageStorageProvider<'_, '_, '_, T> {
    fn gas_params(&self) -> &GasParams {
        &self.gas_params
    }

    fn remaining_gas(&self) -> u64 {
        self.gas.remaining()
    }

    fn charge_gas(&mut self, gas: u64) -> core::result::Result<(), AccountingError> {
        self.gas
            .try_spend(gas)
            .map_err(|_| AccountingError::OutOfGas)
    }

    fn sload_raw(
        &mut self,
        address: Address,
        key: U256,
        _skip_cold: bool,
    ) -> core::result::Result<SLoad, AccountingError> {
        self.sload_journal(address, key, false)
            .map_err(|_| AccountingError::Fatal)
    }

    fn sstore_raw(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> core::result::Result<SStore, AccountingError> {
        self.sstore_journal(address, key, value, false)
            .map_err(|_| AccountingError::Fatal)
    }

    fn tload_raw(&mut self, address: Address, key: U256) -> U256 {
        self.evm.state_mut().tload(&address, &key)
    }

    fn tstore_raw(&mut self, address: Address, key: U256, value: U256) {
        self.evm.state_mut().tstore(&address, &key, &value);
    }

    fn storage_credit_minting_enabled(&self) -> bool {
        self.tip1060_storage_credit_minting_enabled
    }
}

// ---------------------------------------------------------------------------
// StorageCtx (thread-local accessor)
// ---------------------------------------------------------------------------

scoped_thread_local!(static STORAGE: RefCell<&mut dyn PrecompileStorageProvider>);

/// Thread-local storage accessor that delegates to the current `PrecompileStorageProvider`.
///
/// This is the primary interface used by precompile storage types (`Slot`, `Mapping`, etc.).
/// It must be used within a `StorageCtx::enter` closure.
///
/// Read operations take `&self`, write operations take `&mut self`.
#[derive(Debug, Default, Clone, Copy)]
pub struct StorageCtx;

impl StorageCtx {
    pub fn warm_caller_code_matches(&self, address: Address, hash: B256) -> Result<bool> {
        Self::try_with_storage(|s| s.warm_caller_code_matches(address, hash))
    }
    pub fn config_commitment(&self, address: Address) -> Result<B256> {
        if !self.spec().is_t14() {
            return Ok(B256::ZERO);
        }
        // Reading the field is an account access.
        self.with_account_info(address, |_| Ok(()))?;
        self.loaded_config_commitment(address)
    }
    /// The commitment of an account whose access the caller has already charged.
    pub fn loaded_config_commitment(&self, address: Address) -> Result<B256> {
        if !self.spec().is_t14() {
            return Ok(B256::ZERO);
        }
        Self::try_with_storage(|s| s.config_commitment(address))
    }
    pub fn is_retired_root(&self, address: Address) -> Result<bool> {
        Ok(!self.config_commitment(address)?.is_zero())
    }
    pub fn set_config_commitment(
        &self,
        address: Address,
        value: B256,
        gas: ConfigCommitmentWriteGas,
    ) -> Result<()> {
        Self::try_with_storage(|s| s.set_config_commitment(address, value, gas))
    }

    /// Enter storage context. All storage operations must happen within the closure.
    ///
    /// # Safety (logical)
    ///
    /// The caller must ensure that only one `enter` call is active at a time per thread.
    pub fn enter<S, R>(storage: &mut S, f: impl FnOnce() -> R) -> R
    where
        S: PrecompileStorageProvider,
    {
        // SAFETY: `scoped_tls` ensures the pointer is only accessible within the closure scope.
        let storage: &mut dyn PrecompileStorageProvider = storage;
        let storage_static: &mut (dyn PrecompileStorageProvider + 'static) =
            unsafe { std::mem::transmute(storage) };
        let cell = RefCell::new(storage_static);
        STORAGE.set(&cell, f)
    }

    /// Execute an infallible function with access to the current thread-local storage provider.
    ///
    /// # Panics
    /// Panics if no storage context is set.
    fn with_storage<F, R>(f: F) -> R
    where
        F: FnOnce(&mut dyn PrecompileStorageProvider) -> R,
    {
        assert!(
            STORAGE.is_set(),
            "No storage context. 'StorageCtx::enter' must be called first"
        );
        STORAGE.with(|cell| {
            let mut guard = cell.borrow_mut();
            f(&mut **guard)
        })
    }

    /// Execute a (fallible) function with access to the current thread-local storage provider.
    fn try_with_storage<F, R>(f: F) -> Result<R>
    where
        F: FnOnce(&mut dyn PrecompileStorageProvider) -> Result<R>,
    {
        if !STORAGE.is_set() {
            return Err(TempoPrecompileError::Fatal(
                "No storage context. 'StorageCtx::enter' must be called first".to_string(),
            ));
        }
        STORAGE.with(|cell| {
            let mut guard = cell.borrow_mut();
            f(&mut **guard)
        })
    }

    // -- PrecompileStorageProvider method delegations --

    /// Executes a closure with access to the account info, returning the closure's result.
    pub fn with_account_info<T>(
        &self,
        address: Address,
        mut f: impl FnMut(&AccountInfo) -> Result<T>,
    ) -> Result<T> {
        let mut result: Option<Result<T>> = None;
        Self::try_with_storage(|s| {
            s.with_account_info(address, &mut |info| {
                result = Some(f(info));
            })
        })?;
        result.unwrap()
    }

    /// Returns the chain ID.
    pub fn chain_id(&self) -> u64 {
        Self::with_storage(|s| s.chain_id())
    }

    /// Returns the current block timestamp.
    pub fn timestamp(&self) -> U256 {
        Self::with_storage(|s| s.timestamp())
    }

    /// Returns the current block beneficiary (coinbase).
    pub fn beneficiary(&self) -> Address {
        Self::with_storage(|s| s.beneficiary())
    }

    /// Returns the current block number.
    pub fn block_number(&self) -> u64 {
        Self::with_storage(|s| s.block_number())
    }

    /// Sets the bytecode at the given address.
    pub fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        Self::try_with_storage(|s| s.set_code(address, code))
    }

    /// Performs an SLOAD operation (persistent storage read).
    pub fn sload(&self, address: Address, key: U256) -> Result<U256> {
        Self::try_with_storage(|s| s.sload(address, key))
    }

    /// Performs a TLOAD operation (transient storage read).
    pub fn tload(&self, address: Address, key: U256) -> Result<U256> {
        Self::try_with_storage(|s| s.tload(address, key))
    }

    /// Performs an SSTORE operation (persistent storage write).
    pub fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        Self::try_with_storage(|s| s.sstore(address, key, value))
    }

    /// Performs a TSTORE operation (transient storage write).
    pub fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        Self::try_with_storage(|s| s.tstore(address, key, value))
    }

    /// Emits an event from the given contract address.
    pub fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        Self::try_with_storage(|s| s.emit_event(address, event))
    }

    /// Adds refund to the gas refund counter.
    pub fn refund_gas(&mut self, gas: i64) {
        Self::with_storage(|s| s.refund_gas(gas))
    }

    /// Returns the gas used so far.
    pub fn gas_used(&self) -> u64 {
        Self::with_storage(|s| s.gas_used())
    }

    /// Returns the gas refunded so far.
    pub fn gas_refunded(&self) -> i64 {
        Self::with_storage(|s| s.gas_refunded())
    }

    /// Returns the currently active hardfork.
    pub fn spec(&self) -> TempoHardfork {
        Self::with_storage(|s| s.spec())
    }

    /// Returns whether the current call context is static.
    pub fn is_static(&self) -> bool {
        Self::with_storage(|s| s.is_static())
    }

    pub fn set_tip1060_storage_credits(&mut self, enabled: bool) {
        Self::with_storage(|s| s.set_tip1060_storage_credits(enabled))
    }

    pub fn set_tip1060_storage_credit_minting(&mut self, enabled: bool) {
        Self::with_storage(|s| s.set_tip1060_storage_credit_minting(enabled))
    }

    /// Creates a journal checkpoint and returns a RAII guard.
    ///
    /// All state mutations after this call will be atomically reverted if the
    /// guard is dropped without calling [`CheckpointGuard::commit`].
    pub fn checkpoint(&mut self) -> CheckpointGuard {
        let checkpoint = Self::with_storage(|s| {
            if s.spec().is_t1c() {
                Some(s.checkpoint())
            } else {
                None
            }
        });

        CheckpointGuard { checkpoint }
    }

    /// Deducts gas from the remaining gas and returns an error if insufficient.
    pub fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        Self::try_with_storage(|s| s.deduct_gas(gas))
    }

    /// Computes keccak256 and charges the appropriate gas.
    pub fn keccak256(&self, data: &[u8]) -> Result<B256> {
        Self::try_with_storage(|s| s.keccak256(data))
    }

    /// Recovers the signer address from an ECDSA signature.
    ///
    /// Only accepts `v` values of `27` or `28` per TIP-1004.
    /// Returns `Ok(None)` on invalid signatures.
    pub fn recover_signer(&self, digest: B256, v: u8, r: B256, s: B256) -> Result<Option<Address>> {
        Self::try_with_storage(|provider| provider.recover_signer(digest, v, r, s))
    }
}

// ---------------------------------------------------------------------------
// CheckpointGuard
// ---------------------------------------------------------------------------

/// RAII guard for atomic state mutation batching.
///
/// On drop, automatically reverts all state changes made since the checkpoint
/// unless [`commit`](CheckpointGuard::commit) was called.
///
/// Only active on T1C+ hardforks; prior to that it is a no-op.
pub struct CheckpointGuard {
    checkpoint: Option<StateCheckpoint>,
}

impl CheckpointGuard {
    /// Commits all state changes since the checkpoint.
    pub fn commit(mut self) {
        if let Some(cp) = self.checkpoint.take() {
            StorageCtx::with_storage(|s| s.checkpoint_commit(cp));
        }
    }
}

impl Drop for CheckpointGuard {
    fn drop(&mut self) {
        if let Some(cp) = self.checkpoint.take() {
            StorageCtx::with_storage(|s| s.checkpoint_revert(cp));
        }
    }
}

// ---------------------------------------------------------------------------
// ReadOnlyStorageProvider — for reading precompile storage outside EVM execution
// ---------------------------------------------------------------------------
// Ported from Tempo writer: crates/revm/src/common.rs ReadOnlyStorageProvider


/// State read by [`ReadOnlyStorageProvider`], without loading it into an EVM.
pub trait ReadOnlyState {
    fn account(&mut self, address: Address) -> Result<Option<AccountInfo>>;
    fn storage(&mut self, address: Address, key: U256) -> Result<U256>;
}

impl<DB: evm2::evm::DatabaseRef + ?Sized> ReadOnlyState for &DB {
    fn account(&mut self, address: Address) -> Result<Option<AccountInfo>> {
        self.get_account(&address)
            .map_err(|e| TempoPrecompileError::Fatal(format!("basic_ref: {e:?}")))
    }

    fn storage(&mut self, address: Address, key: U256) -> Result<U256> {
        self.get_storage(&address, &key)
            .map_err(|e| TempoPrecompileError::Fatal(format!("storage_ref: {e:?}")))
    }
}

#[cfg(test)]
impl<ExtDB: evm2::evm::DynDatabase> ReadOnlyState for &mut evm2::evm::CacheDB<ExtDB> {
    fn account(&mut self, address: Address) -> Result<Option<AccountInfo>> {
        evm2::evm::DynDatabase::get_account(*self, &address)
            .map_err(|e| TempoPrecompileError::Fatal(format!("basic_ref: {e:?}")))
    }

    fn storage(&mut self, address: Address, key: U256) -> Result<U256> {
        evm2::evm::DynDatabase::get_storage(*self, &address, &key)
            .map_err(|e| TempoPrecompileError::Fatal(format!("storage_ref: {e:?}")))
    }
}

#[cfg(test)]
impl ReadOnlyState for &mut evm2::evm::EmptyDB {
    fn account(&mut self, _address: Address) -> Result<Option<AccountInfo>> {
        Ok(None)
    }

    fn storage(&mut self, _address: Address, _key: U256) -> Result<U256> {
        Ok(U256::ZERO)
    }
}

/// Reads through the EVM's accepted state without warming or journaling anything.
impl<T: EvmTypes> ReadOnlyState for &mut Evm<'_, T> {
    fn account(&mut self, address: Address) -> Result<Option<AccountInfo>> {
        self.read_account_info(&address)
            .map_err(|e| TempoPrecompileError::Fatal(format!("basic_ref: {e:?}")))
    }

    fn storage(&mut self, address: Address, key: U256) -> Result<U256> {
        self.state_mut()
            .storage_slot_untracked(&address, &key)
            .map_err(|e| TempoPrecompileError::Fatal(format!("storage_ref: {e:?}")))
    }
}

/// Read-only storage provider for accessing precompile state outside EVM execution.
///
/// Used by `caller_gas_allowance` to read TIP-20 balances and FeeManager
/// preferences during `estimateGas` without executing in the EVM.
///
/// Only read operations are supported; all write operations panic.
pub struct ReadOnlyStorageProvider<S> {
    state: S,
    spec: TempoHardfork,
    chain_id: u64,
}

impl<S: ReadOnlyState> ReadOnlyStorageProvider<S> {
    pub fn new(state: S, spec: TempoHardfork, chain_id: u64) -> Self {
        Self {
            state,
            spec,
            chain_id,
        }
    }
}

impl<S: ReadOnlyState> PrecompileStorageProvider for ReadOnlyStorageProvider<S> {
    fn chain_id(&self) -> u64 {
        self.chain_id
    }
    fn timestamp(&self) -> U256 {
        U256::ZERO
    }
    fn beneficiary(&self) -> Address {
        Address::ZERO
    }
    fn block_number(&self) -> u64 {
        0
    }
    fn set_code(&mut self, _: Address, _: Bytecode) -> Result<()> {
        unreachable!("read-only provider")
    }
    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        let info = self.state.account(address)?.unwrap_or_default();
        f(&info);
        Ok(())
    }
    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.state.storage(address, key)
    }
    fn tload(&mut self, _: Address, _: U256) -> Result<U256> {
        Ok(U256::ZERO) // transient storage is empty outside execution
    }
    fn sstore(&mut self, _: Address, _: U256, _: U256) -> Result<()> {
        unreachable!("read-only provider")
    }
    fn tstore(&mut self, _: Address, _: U256, _: U256) -> Result<()> {
        unreachable!("read-only provider")
    }
    fn emit_event(&mut self, _: Address, _: LogData) -> Result<()> {
        unreachable!("read-only provider")
    }
    fn deduct_gas(&mut self, _: u64) -> Result<()> {
        Ok(()) // no gas metering in read-only mode
    }
    fn refund_gas(&mut self, _: i64) {}
    fn gas_used(&self) -> u64 {
        0
    }
    fn gas_refunded(&self) -> i64 {
        0
    }
    fn spec(&self) -> TempoHardfork {
        self.spec
    }
    fn is_static(&self) -> bool {
        true
    }
    fn checkpoint(&mut self) -> StateCheckpoint {
        unreachable!("read-only provider")
    }
    fn checkpoint_commit(&mut self, _: StateCheckpoint) {
        unreachable!("read-only provider")
    }
    fn checkpoint_revert(&mut self, _: StateCheckpoint) {
        unreachable!("read-only provider")
    }
}

/// Reads precompile storage in a read-only context, outside EVM execution.
///
/// Sets up a `StorageCtx` backed by `ReadOnlyStorageProvider`, executes the
/// closure, and tears down. Used for `caller_gas_allowance` to read TIP-20
/// balances and FeeManager preferences.
pub fn with_read_only_storage_ctx<S, R>(
    state: S,
    spec: TempoHardfork,
    chain_id: u64,
    f: impl FnOnce() -> R,
) -> R
where
    S: ReadOnlyState,
{
    let mut provider = ReadOnlyStorageProvider::new(state, spec, chain_id);
    StorageCtx::enter(&mut provider, f)
}

/// One persistent storage access recorded by [`AccessLogProvider`].
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageAccess {
    Load(Address, U256),
    Store(Address, U256),
}

/// Test provider that records every SLOAD/SSTORE in order and, unlike the wrapped
/// [`TestStorageProvider`](super::test_utils::TestStorageProvider), charges EIP-2929
/// SLOAD gas (2100 cold / 100 warm) and account-load gas (2600 cold / 100 warm) so
/// storage-controlled loops and account checks can run out of gas.
#[cfg(test)]
pub(crate) struct AccessLogProvider {
    pub(crate) inner: super::test_utils::TestStorageProvider,
    pub(crate) accesses: Vec<StorageAccess>,
    warm: std::collections::HashSet<(Address, U256)>,
    warm_accounts: std::collections::HashSet<Address>,
}

#[cfg(test)]
impl AccessLogProvider {
    pub(crate) fn new(spec: TempoHardfork) -> Self {
        Self {
            inner: super::test_utils::TestStorageProvider::new(spec),
            accesses: Vec::new(),
            warm: Default::default(),
            warm_accounts: Default::default(),
        }
    }

    /// Accesses to `address` recorded since the log was last cleared.
    pub(crate) fn accesses_of(&self, address: Address) -> Vec<StorageAccess> {
        self.accesses
            .iter()
            .copied()
            .filter(|access| match access {
                StorageAccess::Load(a, _) | StorageAccess::Store(a, _) => *a == address,
            })
            .collect()
    }
}

#[cfg(test)]
impl PrecompileStorageProvider for AccessLogProvider {
    fn chain_id(&self) -> u64 {
        self.inner.chain_id()
    }
    fn timestamp(&self) -> U256 {
        self.inner.timestamp()
    }
    fn beneficiary(&self) -> Address {
        self.inner.beneficiary()
    }
    fn block_number(&self) -> u64 {
        self.inner.block_number()
    }
    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        self.inner.set_code(address, code)
    }
    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        let cold = self.warm_accounts.insert(address);
        self.inner.deduct_gas(if cold { 2_600 } else { 100 })?;
        self.inner.with_account_info(address, f)
    }
    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.accesses.push(StorageAccess::Load(address, key));
        let cold = self.warm.insert((address, key));
        self.inner.deduct_gas(if cold { 2_100 } else { 100 })?;
        self.inner.sload(address, key)
    }
    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.inner.tload(address, key)
    }
    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        self.accesses.push(StorageAccess::Store(address, key));
        self.warm.insert((address, key));
        self.inner.sstore(address, key, value)
    }
    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        self.inner.tstore(address, key, value)
    }
    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        self.inner.emit_event(address, event)
    }
    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        self.inner.deduct_gas(gas)
    }
    fn refund_gas(&mut self, gas: i64) {
        self.inner.refund_gas(gas)
    }
    fn gas_used(&self) -> u64 {
        self.inner.gas_used()
    }
    fn gas_refunded(&self) -> i64 {
        self.inner.gas_refunded()
    }
    fn spec(&self) -> TempoHardfork {
        self.inner.spec()
    }
    fn is_static(&self) -> bool {
        self.inner.is_static()
    }
    fn set_tip1060_storage_credits(&mut self, enabled: bool) {
        self.inner.set_tip1060_storage_credits(enabled)
    }
    fn set_tip1060_storage_credit_minting(&mut self, enabled: bool) {
        self.inner.set_tip1060_storage_credit_minting(enabled)
    }
    fn checkpoint(&mut self) -> StateCheckpoint {
        self.inner.checkpoint()
    }
    fn checkpoint_commit(&mut self, checkpoint: StateCheckpoint) {
        self.inner.checkpoint_commit(checkpoint)
    }
    fn checkpoint_revert(&mut self, checkpoint: StateCheckpoint) {
        self.inner.checkpoint_revert(checkpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use evm2::evm::EmptyDB;

    #[test]
    fn contract_storage_reader_load_returns_zero_from_empty_db() {
        let addr = address!("0x1111111111111111111111111111111111111111");
        let reader = ContractStorageReader::new(addr);
        let value =
            with_read_only_storage_ctx(&mut EmptyDB::default(), TempoHardfork::T3, 4217, || {
                reader.load(U256::from(42u8))
            })
            .unwrap();
        assert_eq!(value, U256::ZERO);
    }

    // Mirrors official v1.16.0 storage/evm.rs `test_sstore_reentrancy_sentry_blocks_dirty_write`.
    #[test]
    fn sstore_stipend_sentry_blocks_dirty_write_from_t12() {
        use crate::tempo::api::TempoEvmTypes;
        use crate::tempo::block::TempoBlockEnv;
        use evm2::interpreter::GasTracker;

        let address = address!("0x5555555555555555555555555555555555555555");
        let key = U256::from(42);
        for spec in [TempoHardfork::T11, TempoHardfork::T12] {
            let mut evm =
                crate::tempo::api::new_tempo_evm(
                    spec,
                    4217,
                    TempoBlockEnv::default(),
                    EmptyDB::default(),
                );
            let call_stipend = evm.version().gas_params.get(evm2::version::GasId::CallStipend);
            let mut with_gas = |gas: u64,
                                f: &mut dyn FnMut(
                &mut LeafageStorageProvider<'_, '_, '_, TempoEvmTypes>,
            )| {
                let mut tracker = GasTracker::new(gas);
                let mut provider = LeafageStorageProvider::new(&mut evm, &mut tracker, spec, false);
                f(&mut provider);
            };

            with_gas(u64::MAX, &mut |p| p.sstore(address, key, U256::ONE).unwrap());
            with_gas(call_stipend, &mut |p| {
                let result = p.sstore(address, key, U256::from(2));
                if spec.is_t12() {
                    assert_eq!(result, Err(TempoPrecompileError::OutOfGas));
                } else {
                    result.expect("pre-T12 SSTORE at stipend keeps the historical behavior");
                }
            });
            let expected = if spec.is_t12() { U256::ONE } else { U256::from(2) };
            with_gas(u64::MAX, &mut |p| {
                assert_eq!(p.sload(address, key).unwrap(), expected, "{spec:?}")
            });
        }
    }

    #[test]
    fn contract_storage_reader_store_is_unreachable() {
        let mut reader = ContractStorageReader::new(Address::ZERO);
        let err = reader.store(U256::ZERO, U256::ONE).unwrap_err();
        match err {
            TempoPrecompileError::Fatal(msg) => assert!(
                msg.contains("read-only"),
                "expected read-only error, got {msg}",
            ),
            other => panic!("expected Fatal, got {other:?}"),
        }
    }
}
