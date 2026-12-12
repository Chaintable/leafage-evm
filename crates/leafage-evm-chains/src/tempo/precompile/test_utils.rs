//! Shared in-memory storage provider for Tempo precompile tests.

use std::collections::HashMap;

use alloy::primitives::{Address, Bytes, LogData, B256, U256};
use evm2::bytecode::Bytecode;
use evm2::evm::{SLoad, SStore};
use evm2::precompiles::{PrecompileError, PrecompileResult};
use evm2::version::{GasId, GasParams};
use evm2::AccountInfo;

use super::error::{Result, TempoPrecompileError};
use super::storage::{PrecompileStorageProvider, StateCheckpoint};
use super::storage_credits::{account_storage_write, AccountingError, StorageCreditsBackend};
use crate::tempo::hardfork::TempoHardfork;

/// Returns whether a precompile call reverted.
pub(crate) fn is_revert(result: &PrecompileResult) -> bool {
    matches!(result, Err(PrecompileError::Revert(_)))
}

/// Returns the output of a successful or reverted precompile call.
pub(crate) fn output_bytes(result: &PrecompileResult) -> Bytes {
    match result {
        Ok(output) => Bytes::copy_from_slice(output.bytes()),
        Err(PrecompileError::Revert(bytes)) => bytes.clone(),
        Err(error) => panic!("expected success or revert, got {error:?}"),
    }
}

#[derive(Clone)]
struct Snapshot {
    storage: HashMap<(Address, U256), U256>,
    transient: HashMap<(Address, U256), U256>,
    accounts: HashMap<Address, AccountInfo>,
    events: HashMap<Address, Vec<LogData>>,
}

/// Write-enabled [`PrecompileStorageProvider`] used by unit and dispatch tests.
pub(crate) struct TestStorageProvider {
    storage: HashMap<(Address, U256), U256>,
    transient: HashMap<(Address, U256), U256>,
    accounts: HashMap<Address, AccountInfo>,
    commitments: HashMap<Address, B256>,
    events: HashMap<Address, Vec<LogData>>,
    snapshots: Vec<Snapshot>,
    chain_id: u64,
    timestamp: U256,
    beneficiary: Address,
    block_number: u64,
    spec: TempoHardfork,
    is_static: bool,
    gas_limit: u64,
    gas_remaining: u64,
    gas_refunded: i64,
    gas_params: GasParams,
    tip1060_storage_credits_enabled: bool,
    tip1060_storage_credit_minting_enabled: bool,
    sload_count: u64,
    sstore_count: u64,
}

/// OSAKA gas parameters with the T7 storage-credit SSTORE overrides.
fn test_gas_params(spec: TempoHardfork) -> GasParams {
    let mut params = evm2::Version::new(evm2::SpecId::OSAKA).gas_params;
    if spec.is_t7() {
        params[GasId::SstoreSetWithoutLoadCost] = 5_000;
        params[GasId::SstoreSetRefund] = 5_000;
        params[GasId::SstoreClearingSlotRefund] = 0;
    }
    params
}

impl TestStorageProvider {
    pub(crate) fn new(spec: TempoHardfork) -> Self {
        Self {
            storage: HashMap::new(),
            transient: HashMap::new(),
            accounts: HashMap::new(),
            commitments: HashMap::new(),
            events: HashMap::new(),
            snapshots: Vec::new(),
            chain_id: 1,
            timestamp: U256::ZERO,
            beneficiary: Address::ZERO,
            block_number: 0,
            spec,
            is_static: false,
            gas_limit: u64::MAX,
            gas_remaining: u64::MAX,
            gas_refunded: 0,
            gas_params: test_gas_params(spec),
            tip1060_storage_credits_enabled: spec.is_t7(),
            tip1060_storage_credit_minting_enabled: true,
            sload_count: 0,
            sstore_count: 0,
        }
    }

    pub(crate) fn set_commitment(&mut self, address: Address, value: B256) {
        self.commitments.insert(address, value);
    }

    /// Resets the persistent-storage access counters.
    pub(crate) fn reset_counters(&mut self) {
        self.sload_count = 0;
        self.sstore_count = 0;
    }

    pub(crate) fn counter_sload(&self) -> u64 {
        self.sload_count
    }

    pub(crate) fn counter_sstore(&self) -> u64 {
        self.sstore_count
    }

    pub(crate) fn storage(&self, address: Address, slot: U256) -> U256 {
        self.storage
            .get(&(address, slot))
            .copied()
            .unwrap_or(U256::ZERO)
    }

    pub(crate) fn has_storage_entry(&self, address: Address, slot: U256) -> bool {
        self.storage.contains_key(&(address, slot))
    }

    pub(crate) fn storage_len(&self) -> usize {
        self.storage.len()
    }

    pub(crate) fn transient(&self, address: Address, slot: U256) -> U256 {
        self.transient
            .get(&(address, slot))
            .copied()
            .unwrap_or(U256::ZERO)
    }

    pub(crate) fn events(&self, address: Address) -> &[LogData] {
        self.events.get(&address).map(Vec::as_slice).unwrap_or(&[])
    }

    pub(crate) fn account(&self, address: Address) -> Option<&AccountInfo> {
        self.accounts.get(&address)
    }

    pub(crate) fn set_spec(&mut self, spec: TempoHardfork) {
        self.spec = spec;
        self.gas_params = test_gas_params(spec);
        self.tip1060_storage_credits_enabled = spec.is_t7();
    }

    pub(crate) fn set_timestamp(&mut self, timestamp: U256) {
        self.timestamp = timestamp;
    }

    pub(crate) fn set_block_number(&mut self, block_number: u64) {
        self.block_number = block_number;
    }

    pub(crate) fn set_static(&mut self, is_static: bool) {
        self.is_static = is_static;
    }

    pub(crate) fn set_gas_limit(&mut self, gas_limit: u64) {
        self.gas_limit = gas_limit;
        self.gas_remaining = gas_limit;
        self.gas_refunded = 0;
    }
}

impl PrecompileStorageProvider for TestStorageProvider {
    fn config_commitment(&mut self, address: Address) -> Result<B256> {
        Ok(self.commitments.get(&address).copied().unwrap_or_default())
    }

    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn timestamp(&self) -> U256 {
        self.timestamp
    }

    fn beneficiary(&self) -> Address {
        self.beneficiary
    }

    fn block_number(&self) -> u64 {
        self.block_number
    }

    fn set_code(&mut self, address: Address, code: Bytecode) -> Result<()> {
        let account = self.accounts.entry(address).or_default();
        account.code_hash = code.hash_slow();
        account.code = Some(code);
        Ok(())
    }

    fn with_account_info(
        &mut self,
        address: Address,
        f: &mut dyn FnMut(&AccountInfo),
    ) -> Result<()> {
        f(self.accounts.entry(address).or_default());
        Ok(())
    }

    fn sload(&mut self, address: Address, key: U256) -> Result<U256> {
        self.sload_count += 1;
        Ok(self.storage(address, key))
    }

    fn tload(&mut self, address: Address, key: U256) -> Result<U256> {
        Ok(self.transient(address, key))
    }

    fn sstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        self.sstore_count += 1;
        let present_value = self.storage(address, key);
        self.storage.insert((address, key), value);
        if self.tip1060_storage_credits_enabled {
            let result = SStore {
                original_value: present_value,
                present_value,
                new_value: value,
                is_cold: false,
                _non_exhaustive: (),
            };
            account_storage_write(self, address, Some(key), &result).map_err(|error| match error {
                AccountingError::OutOfGas => TempoPrecompileError::OutOfGas,
                AccountingError::Fatal => {
                    TempoPrecompileError::Fatal("storage credit accounting failed".into())
                }
            })?;
        }
        Ok(())
    }

    fn tstore(&mut self, address: Address, key: U256, value: U256) -> Result<()> {
        self.transient.insert((address, key), value);
        Ok(())
    }

    fn emit_event(&mut self, address: Address, event: LogData) -> Result<()> {
        self.events.entry(address).or_default().push(event);
        Ok(())
    }

    fn deduct_gas(&mut self, gas: u64) -> Result<()> {
        self.gas_remaining = self
            .gas_remaining
            .checked_sub(gas)
            .ok_or(TempoPrecompileError::OutOfGas)?;
        Ok(())
    }

    fn refund_gas(&mut self, gas: i64) {
        self.gas_refunded = self.gas_refunded.saturating_add(gas);
    }

    fn gas_used(&self) -> u64 {
        self.gas_limit - self.gas_remaining
    }

    fn gas_refunded(&self) -> i64 {
        self.gas_refunded
    }

    fn spec(&self) -> TempoHardfork {
        self.spec
    }

    fn is_static(&self) -> bool {
        self.is_static
    }

    fn set_tip1060_storage_credits(&mut self, enabled: bool) {
        self.tip1060_storage_credits_enabled = enabled && self.spec.is_t7();
    }

    fn set_tip1060_storage_credit_minting(&mut self, enabled: bool) {
        self.tip1060_storage_credit_minting_enabled = enabled;
    }

    fn checkpoint(&mut self) -> StateCheckpoint {
        let journal_i = self.snapshots.len();
        self.snapshots.push(Snapshot {
            storage: self.storage.clone(),
            transient: self.transient.clone(),
            accounts: self.accounts.clone(),
            events: self.events.clone(),
        });
        StateCheckpoint::new(journal_i, 0)
    }

    fn checkpoint_commit(&mut self, checkpoint: StateCheckpoint) {
        assert_eq!(checkpoint.journal_len(), self.snapshots.len() - 1);
        self.snapshots.pop();
    }

    fn checkpoint_revert(&mut self, checkpoint: StateCheckpoint) {
        assert_eq!(checkpoint.journal_len(), self.snapshots.len() - 1);
        let snapshot = self.snapshots.pop().expect("checkpoint snapshot exists");
        self.storage = snapshot.storage;
        self.transient = snapshot.transient;
        self.accounts = snapshot.accounts;
        self.events = snapshot.events;
    }
}

impl StorageCreditsBackend for TestStorageProvider {
    fn gas_params(&self) -> &GasParams {
        &self.gas_params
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
    ) -> core::result::Result<SLoad, AccountingError> {
        Ok(SLoad {
            value: self.storage(address, key),
            is_cold: false,
            _non_exhaustive: (),
        })
    }

    fn sstore_raw(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> core::result::Result<SStore, AccountingError> {
        let present_value = self.storage(address, key);
        self.storage.insert((address, key), value);
        Ok(SStore {
            original_value: present_value,
            present_value,
            new_value: value,
            is_cold: false,
            _non_exhaustive: (),
        })
    }

    fn tload_raw(&mut self, address: Address, key: U256) -> U256 {
        self.transient(address, key)
    }

    fn tstore_raw(&mut self, address: Address, key: U256, value: U256) {
        self.transient.insert((address, key), value);
    }

    fn storage_credit_minting_enabled(&self) -> bool {
        self.tip1060_storage_credit_minting_enabled
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{address, Bytes};

    use super::*;
    use crate::tempo::precompile::storage::StorageCtx;

    #[test]
    fn writes_persistent_and_transient_storage() {
        let mut provider = TestStorageProvider::new(TempoHardfork::T10);
        let address = address!("0x1111111111111111111111111111111111111111");

        StorageCtx::enter(&mut provider, || {
            StorageCtx.sstore(address, U256::from(1), U256::from(2))?;
            StorageCtx.tstore(address, U256::from(3), U256::from(4))
        })
        .unwrap();

        assert_eq!(provider.storage(address, U256::from(1)), U256::from(2));
        assert_eq!(provider.transient(address, U256::from(3)), U256::from(4));
    }

    #[test]
    fn checkpoint_reverts_storage_code_and_events() {
        let mut provider = TestStorageProvider::new(TempoHardfork::T10);
        let address = address!("0x2222222222222222222222222222222222222222");

        StorageCtx::enter(&mut provider, || {
            let mut storage = StorageCtx;
            let checkpoint = storage.checkpoint();
            storage.sstore(address, U256::ZERO, U256::ONE)?;
            storage.set_code(address, Bytecode::new_raw(Bytes::from_static(&[0x00])))?;
            storage.emit_event(address, LogData::empty())?;
            drop(checkpoint);
            Result::<()>::Ok(())
        })
        .unwrap();

        assert_eq!(provider.storage(address, U256::ZERO), U256::ZERO);
        assert!(provider.account(address).is_none());
        assert!(provider.events(address).is_empty());
    }
}
