//! EVM storage abstraction layer for Tempo precompile contracts (leafage-evm adaptation).
//!
//! Provides:
//! - [`PrecompileStorageProvider`] trait -- low-level storage operations
//! - [`LeafageStorageProvider`] -- production implementation backed by alloy-evm 0.29.2 EvmInternals
//! - [`StorageCtx`] -- thread-local accessor using `scoped-tls`
//! - [`CheckpointGuard`] -- RAII guard for atomic state mutation batching
//!
//! ## API adaptation notes (alloy-evm 0.29.2)
//!
//! - `chain_id` passed explicitly to `LeafageStorageProvider::new` for convenience
//! - Gas accounting uses the active [`GasParams`], including handler-specific overrides
//! - `with_account_info` uses `load_account_code` + `JournaledAccountTr::account()` for info access
//! - Checkpoint operations delegate to `EvmInternals` (alloy-evm 0.29.2)

use alloy::primitives::{keccak256, Address, Log, LogData, B256, U256};
use alloy_evm::EvmInternals;
use revm::{
    context_interface::cfg::gas_params::GasParams,
    interpreter::gas::{KECCAK256, KECCAK256WORD, LOG},
    state::Bytecode,
};

use scoped_tls::scoped_thread_local;
use std::cell::RefCell;

use super::error::{Result, TempoPrecompileError};
use crate::tempo::hardfork::TempoHardfork;
use crate::tempo::precompile::storage_credits::{
    account_storage_write, AccountingError, StorageCreditsBackend,
};

/// Re-export of `revm::context_interface::journaled_state::JournalCheckpoint`.
///
/// alloy-evm 0.29.2's `EvmInternals` exposes `checkpoint()`, `checkpoint_commit()`,
/// and `checkpoint_revert()` which delegate to the underlying journal. We use the real
/// revm `JournalCheckpoint` type directly.
pub use revm::context_interface::journaled_state::JournalCheckpoint;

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
        f: &mut dyn FnMut(&revm::state::AccountInfo),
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

    /// Creates a new journal checkpoint.
    fn checkpoint(&mut self) -> JournalCheckpoint;

    /// Commits all state changes since the given checkpoint.
    fn checkpoint_commit(&mut self, checkpoint: JournalCheckpoint);

    /// Reverts all state changes back to the given checkpoint.
    fn checkpoint_revert(&mut self, checkpoint: JournalCheckpoint);

    /// Computes keccak256 and charges the appropriate gas.
    fn keccak256(&mut self, data: &[u8]) -> Result<B256> {
        let num_words =
            u64::try_from(data.len().div_ceil(32)).map_err(|_| TempoPrecompileError::OutOfGas)?;
        let price = KECCAK256WORD
            .checked_mul(num_words)
            .and_then(|w: u64| w.checked_add(KECCAK256))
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

/// Production [`PrecompileStorageProvider`] backed by alloy-evm 0.29.2's `EvmInternals`.
///
/// Adapted from Tempo's `EvmPrecompileStorageProvider` with these key differences:
/// - `chain_id` is passed explicitly for convenience
/// - Gas accounting uses configurable [`GasParams`] matching the active handler context
/// - `with_account_info` uses `load_account_code` + `JournaledAccountTr::account().info`
/// - Checkpoint operations delegate to `EvmInternals` (available since alloy-evm 0.29.2)
pub struct LeafageStorageProvider<'a> {
    internals: EvmInternals<'a>,
    gas_remaining: u64,
    gas_refunded: i64,
    gas_limit: u64,
    gas_params: GasParams,
    chain_id: u64,
    spec: TempoHardfork,
    is_static: bool,
    tip1060_storage_credits_enabled: bool,
    tip1060_storage_credit_minting_enabled: bool,
}

impl<'a> LeafageStorageProvider<'a> {
    /// Creates a new storage provider.
    ///
    /// # Arguments
    /// - `internals` -- alloy-evm EvmInternals (journal + block_env)
    /// - `gas_limit` -- maximum gas for this precompile execution
    /// - `chain_id` -- chain ID (passed explicitly since EvmInternals 0.25.2 lacks chain_id())
    /// - `is_static` -- whether this is a STATICCALL context
    pub fn new(
        internals: EvmInternals<'a>,
        gas_limit: u64,
        chain_id: u64,
        is_static: bool,
    ) -> Self {
        // Derive hardfork from block timestamp for archive mode support.
        let timestamp: u64 = internals.block_timestamp().saturating_to();
        let spec = TempoHardfork::for_chain(chain_id, timestamp);
        Self::new_with_spec(internals, gas_limit, chain_id, is_static, spec)
    }

    /// Creates a storage provider with an explicitly selected Tempo hardfork.
    pub fn new_with_spec(
        internals: EvmInternals<'a>,
        gas_limit: u64,
        chain_id: u64,
        is_static: bool,
        spec: TempoHardfork,
    ) -> Self {
        let gas_params = Self::gas_params_for_spec(spec);
        Self::new_with_spec_and_gas_params(
            internals, gas_limit, chain_id, is_static, spec, gas_params,
        )
    }

    /// Creates a storage provider with explicitly supplied gas parameters.
    pub fn new_with_spec_and_gas_params(
        internals: EvmInternals<'a>,
        gas_limit: u64,
        chain_id: u64,
        is_static: bool,
        spec: TempoHardfork,
        gas_params: GasParams,
    ) -> Self {
        Self {
            internals,
            gas_remaining: gas_limit,
            gas_refunded: 0,
            gas_limit,
            gas_params,
            chain_id,
            spec,
            is_static,
            tip1060_storage_credits_enabled: spec.is_t7(),
            tip1060_storage_credit_minting_enabled: true,
        }
    }

    /// Creates a new storage provider with maximum gas limit and non-static context.
    pub fn new_max_gas(internals: EvmInternals<'a>, chain_id: u64) -> Self {
        Self::new(internals, u64::MAX, chain_id, false)
    }

    /// Creates a maximum-gas storage provider with an explicit Tempo hardfork.
    pub fn new_max_gas_with_spec(
        internals: EvmInternals<'a>,
        chain_id: u64,
        spec: TempoHardfork,
    ) -> Self {
        Self::new_with_spec(internals, u64::MAX, chain_id, false, spec)
    }

    /// Constructs a [`GasParams`] matching the TempoEvm configuration for this hardfork.
    fn gas_params_for_spec(spec: TempoHardfork) -> GasParams {
        use revm::context_interface::cfg::gas_params::{GasId, GasParams};
        let mut gp = GasParams::new_spec(revm::primitives::hardfork::SpecId::OSAKA);
        if spec.is_t1() {
            gp.override_gas([
                (GasId::sstore_set_without_load_cost(), 250_000),
                (GasId::create(), 500_000),
                (GasId::tx_create_cost(), 500_000),
                (GasId::new_account_cost(), 250_000),
                (GasId::new_account_cost_for_selfdestruct(), 250_000),
                (GasId::code_deposit_cost(), 1_000),
                (GasId::tx_eip7702_regular_gas(), 12_500),
                (GasId::new(255), 250_000),
            ]);
        }
        if spec.is_t7() {
            gp.override_gas([
                (GasId::sstore_set_without_load_cost(), 5_000),
                (GasId::sstore_set_refund(), 5_000),
                (GasId::sstore_clearing_slot_refund(), 0),
            ]);
        }
        gp
    }
}

impl PrecompileStorageProvider for LeafageStorageProvider<'_> {
    fn warm_caller_code_matches(&mut self, address: Address, hash: B256) -> Result<bool> {
        Ok(self
            .internals
            .load_account_code(address)?
            .data
            .account()
            .info
            .code_hash
            == hash)
    }

    fn config_commitment(&mut self, address: Address) -> Result<B256> {
        Ok(crate::tempo::commitment::read(
            &mut self.internals,
            address,
        )?)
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
                let empty = self
                    .internals
                    .load_account_code(address)?
                    .data
                    .account()
                    .info
                    .is_empty();
                let creation = self.gas_params.get(revm::context_interface::cfg::gas_params::GasId::new_account_cost());
                self.deduct_gas(creation.saturating_sub(UPDATE_GAS))?;
                if empty {
                    self.deduct_gas(creation)?;
                }
            }
            self.internals.set_code(
                address,
                Bytecode::new_legacy(super::configurable_account::CONFIGURABLE_ACCOUNT_CODE),
            )?;
        } else if gas == ConfigCommitmentWriteGas::Intrinsic {
            return Err(TempoPrecompileError::Fatal(
                "commitment already registered".into(),
            ));
        }
        Ok(crate::tempo::commitment::write(
            &mut self.internals,
            address,
            value,
        )?)
    }

    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn timestamp(&self) -> U256 {
        self.internals.block_timestamp()
    }

    fn beneficiary(&self) -> Address {
        self.internals.block_env().beneficiary()
    }

    fn block_number(&self) -> u64 {
        self.internals.block_env().number().to::<u64>()
    }

    #[inline]
    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        // Gas: code-deposit cost per byte * code length (hardfork-aware).
        let deposit_cost = self.gas_params.code_deposit_cost(code.len());
        self.deduct_gas(deposit_cost)?;

        self.internals.set_code(address, code)?;
        Ok(())
    }

    #[inline]
    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&revm::state::AccountInfo),
    ) -> Result<()> {
        // alloy-evm 0.29.2 load_account_code returns StateLoad<Box<dyn JournaledAccountTr>>.
        // Extract info and cold flag, then drop the borrow before calling deduct_gas.
        let (info, is_cold) = {
            let result = self.internals.load_account_code(address)?;
            (result.data.account().info.clone(), result.is_cold)
        };

        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;

        if is_cold {
            self.deduct_gas(self.gas_params.cold_account_additional_cost())?;
        }

        f(&info);
        Ok(())
    }

    #[inline]
    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        let result = self.internals.sload(address, key)?;

        // Gas: WARM_STORAGE_READ_COST + cold storage additional cost if cold
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;

        if result.is_cold {
            self.deduct_gas(self.gas_params.cold_storage_additional_cost())?;
        }

        Ok(result.data)
    }

    #[inline]
    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        Ok(self.internals.tload(address, key))
    }

    #[inline]
    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        // T12+: EIP-2200 sentry. SSTORE fails if the frame only has the call stipend
        // remaining (writer: storage/evm.rs `sstore_inner`).
        if self.spec.is_t12() && self.gas_remaining <= self.gas_params.call_stipend() {
            return Err(TempoPrecompileError::OutOfGas);
        }
        let result = self.internals.sstore(address, key, value)?;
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
        let sstore_data = &result.data;

        // Use GasParams API for all sstore gas (static + dynamic + cold + refund)
        // to ensure exact parity with writer's gas_params.sstore_*() methods.
        let gas_params = self.gas_params.clone();

        // Static gas (sstore_static_gas = WARM_STORAGE_READ_COST = 100 post-Berlin)
        self.deduct_gas(gas_params.sstore_static_gas())?;

        // Dynamic gas (sstore_dynamic_gas handles all EIP-2200 cases)
        let dynamic_gas = gas_params.sstore_dynamic_gas(true, sstore_data, result.is_cold);
        self.deduct_gas(dynamic_gas)?;

        // Refund gas
        let refund = gas_params.sstore_refund(true, sstore_data);
        self.refund_gas(refund);

        Ok(())
    }

    #[inline]
    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        self.deduct_gas(self.gas_params.warm_storage_read_cost())?;
        self.internals.tstore(address, key, value);
        Ok(())
    }

    #[inline]
    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        let gas = LOG.saturating_add(
            self.gas_params
                .log_cost(event.topics().len() as u8, event.data.len() as u64),
        );
        self.deduct_gas(gas)?;

        self.internals.log(Log {
            address,
            data: event,
        });

        Ok(())
    }

    #[inline]
    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        self.gas_remaining = self
            .gas_remaining
            .checked_sub(gas)
            .ok_or(TempoPrecompileError::OutOfGas)?;
        Ok(())
    }

    #[inline]
    fn refund_gas(&mut self, gas: i64) {
        self.gas_refunded = self.gas_refunded.saturating_add(gas);
    }

    #[inline]
    fn gas_used(&self) -> u64 {
        self.gas_limit - self.gas_remaining
    }

    #[inline]
    fn gas_refunded(&self) -> i64 {
        self.gas_refunded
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
    fn checkpoint(&mut self) -> JournalCheckpoint {
        self.internals.checkpoint()
    }

    #[inline]
    fn checkpoint_commit(&mut self, _checkpoint: JournalCheckpoint) {
        self.internals.checkpoint_commit()
    }

    #[inline]
    fn checkpoint_revert(&mut self, checkpoint: JournalCheckpoint) {
        self.internals.checkpoint_revert(checkpoint)
    }
}

impl StorageCreditsBackend for LeafageStorageProvider<'_> {
    fn gas_params(&self) -> revm::context_interface::cfg::gas_params::GasParams {
        self.gas_params.clone()
    }

    fn remaining_gas(&self) -> u64 {
        self.gas_remaining
    }

    fn charge_gas(&mut self, gas: u64) -> core::result::Result<(), AccountingError> {
        self.gas_remaining = self
            .gas_remaining
            .checked_sub(gas)
            .ok_or(AccountingError::OutOfGas)?;
        Ok(())
    }

    fn sload_raw(
        &mut self,
        address: Address,
        key: U256,
        _skip_cold: bool,
    ) -> core::result::Result<revm::interpreter::StateLoad<U256>, AccountingError> {
        self.internals
            .sload(address, key)
            .map_err(|_| AccountingError::Fatal)
    }

    fn sstore_raw(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> core::result::Result<
        revm::interpreter::StateLoad<revm::interpreter::SStoreResult>,
        AccountingError,
    > {
        self.internals
            .sstore(address, key, value)
            .map_err(|_| AccountingError::Fatal)
    }

    fn tload_raw(&mut self, address: Address, key: U256) -> U256 {
        self.internals.tload(address, key)
    }

    fn tstore_raw(&mut self, address: Address, key: U256, value: U256) {
        self.internals.tstore(address, key, value);
    }

    fn storage_credit_minting_enabled(&self) -> bool {
        self.tip1060_storage_credit_minting_enabled
    }
}

// ---------------------------------------------------------------------------
// StorageCtx (thread-local accessor)
// ---------------------------------------------------------------------------

scoped_thread_local!(static STORAGE: RefCell<&mut dyn PrecompileStorageProvider>);

thread_local! {
    static LAST_PRECOMPILE_REFUND: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Sets the gas refund from the current precompile execution.
/// Called from the `tempo_precompile!` macro inside `StorageCtx::enter` closure.
pub fn set_last_precompile_refund(refund: i64) {
    LAST_PRECOMPILE_REFUND.with(|c| c.set(refund));
}

/// Returns and resets the gas refund from the last precompile execution.
pub fn take_last_precompile_refund() -> i64 {
    LAST_PRECOMPILE_REFUND.with(|c| c.replace(0))
}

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
        mut f: impl FnMut(&revm::state::AccountInfo) -> Result<T>,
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
    checkpoint: Option<JournalCheckpoint>,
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

use revm::DatabaseRef;

/// Read-only storage provider for accessing precompile state outside EVM execution.
///
/// Used by `caller_gas_allowance` to read TIP-20 balances and FeeManager
/// preferences during `estimateGas` without starting an EVM context.
///
/// Only read operations are supported; all write operations panic.
pub struct ReadOnlyStorageProvider<'a, DB: DatabaseRef> {
    db: &'a DB,
    spec: TempoHardfork,
    chain_id: u64,
}

impl<'a, DB: DatabaseRef> ReadOnlyStorageProvider<'a, DB>
where
    DB::Error: core::fmt::Debug,
{
    pub fn new(db: &'a DB, spec: TempoHardfork, chain_id: u64) -> Self {
        Self { db, spec, chain_id }
    }
}

impl<DB: DatabaseRef> PrecompileStorageProvider for ReadOnlyStorageProvider<'_, DB>
where
    DB::Error: core::fmt::Debug,
{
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
        f: &mut dyn FnMut(&revm::state::AccountInfo),
    ) -> Result<()> {
        let info = self
            .db
            .basic_ref(address)
            .map_err(|e| TempoPrecompileError::Fatal(format!("basic_ref: {e:?}")))?
            .unwrap_or_default();
        f(&info);
        Ok(())
    }
    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.db
            .storage_ref(address, key)
            .map_err(|e| TempoPrecompileError::Fatal(format!("storage_ref: {e:?}")))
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
    fn checkpoint(&mut self) -> JournalCheckpoint {
        unreachable!("read-only provider")
    }
    fn checkpoint_commit(&mut self, _: JournalCheckpoint) {
        unreachable!("read-only provider")
    }
    fn checkpoint_revert(&mut self, _: JournalCheckpoint) {
        unreachable!("read-only provider")
    }
}

/// Reads precompile storage in a read-only context, outside EVM execution.
///
/// Sets up a `StorageCtx` backed by `ReadOnlyStorageProvider`, executes the
/// closure, and tears down. Used for `caller_gas_allowance` to read TIP-20
/// balances and FeeManager preferences.
pub fn with_read_only_storage_ctx<DB, R>(
    db: &DB,
    spec: TempoHardfork,
    chain_id: u64,
    f: impl FnOnce() -> R,
) -> R
where
    DB: DatabaseRef,
    DB::Error: core::fmt::Debug,
{
    let mut provider = ReadOnlyStorageProvider::new(db, spec, chain_id);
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
        f: &mut dyn FnMut(&revm::state::AccountInfo),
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
    fn checkpoint(&mut self) -> JournalCheckpoint {
        self.inner.checkpoint()
    }
    fn checkpoint_commit(&mut self, checkpoint: JournalCheckpoint) {
        self.inner.checkpoint_commit(checkpoint)
    }
    fn checkpoint_revert(&mut self, checkpoint: JournalCheckpoint) {
        self.inner.checkpoint_revert(checkpoint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use revm::database::EmptyDB;

    #[test]
    fn contract_storage_reader_load_returns_zero_from_empty_db() {
        let addr = address!("0x1111111111111111111111111111111111111111");
        let reader = ContractStorageReader::new(addr);
        let value =
            with_read_only_storage_ctx(&EmptyDB::default(), TempoHardfork::T3, 4217, || {
                reader.load(U256::from(42u8))
            })
            .unwrap();
        assert_eq!(value, U256::ZERO);
    }

    // Mirrors official v1.16.0 storage/evm.rs `test_sstore_reentrancy_sentry_blocks_dirty_write`.
    #[test]
    fn sstore_stipend_sentry_blocks_dirty_write_from_t12() {
        use crate::tempo::api::TempoEvm;
        use alloy_evm::{EvmEnv, EvmInternals};
        use revm::context::{BlockEnv, CfgEnv};
        use revm::database::CacheDB;
        use revm::inspector::NoOpInspector;

        let address = address!("0x5555555555555555555555555555555555555555");
        let key = U256::from(42);
        for spec in [TempoHardfork::T11, TempoHardfork::T12] {
            let mut cfg = CfgEnv::new_with_spec(spec);
            cfg.chain_id = 4217;
            let env = EvmEnv::new(cfg, BlockEnv::default());
            let mut evm =
                TempoEvm::new(env, CacheDB::new(EmptyDB::default()), NoOpInspector, false);
            let call_stipend = evm.inner.ctx.cfg.gas_params.call_stipend();
            let mut with_gas = |gas: u64, f: &mut dyn FnMut(&mut LeafageStorageProvider<'_>)| {
                let internals = EvmInternals::from_context(&mut evm.inner.ctx);
                let mut provider =
                    LeafageStorageProvider::new_with_spec(internals, gas, 4217, false, spec);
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
