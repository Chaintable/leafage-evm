//! How the BSC Writer writes a block down: like go-ethereum's, but it also lists the contracts
//! whose storage was only read.

use crate::pipeline::chain::StorageSlots;
use crate::pipeline::evm2::GethFormat;
use crate::pipeline::replay::OutputFormat;
use crate::pipeline::types::{BlockFile, PipelineTransaction};
use alloy::consensus::TxEnvelope;
use alloy::primitives::Address;
use anyhow::Result;
use evm2::block::bundle_state::BundleState;
use evm2::evm::TxStateChanges;
use evm2::{EvmTypes, TxResult};
use leafage_evm_types::BlockStorageDiff;
use std::collections::BTreeSet;

#[derive(Default)]
pub(crate) struct BscFormat {
    geth: GethFormat,
    /// Contracts with storage a transaction read or wrote.
    storage_contracts: BTreeSet<Address>,
}

impl<T: EvmTypes> OutputFormat<T> for BscFormat {
    type Inspector = <GethFormat as OutputFormat<T>>::Inspector;

    fn inspector(&self) -> Self::Inspector {
        OutputFormat::<T>::inspector(&self.geth)
    }

    fn transaction_state(&mut self, state: TxStateChanges<'_>) {
        for account in state.account_changes() {
            if !account.storage.slots.is_empty() {
                self.storage_contracts.insert(account.address);
            }
        }
    }

    fn add_transaction(
        &mut self,
        file: &mut BlockFile,
        tx: PipelineTransaction,
        envelope: &TxEnvelope,
        result: &TxResult<T>,
        inspector: Option<Self::Inspector>,
    ) -> Result<()> {
        OutputFormat::<T>::add_transaction(&mut self.geth, file, tx, envelope, result, inspector)
    }

    fn storage_contracts(&self, changes: &BundleState) -> Vec<Address> {
        let mut contracts = self.storage_contracts.clone();
        contracts.extend(OutputFormat::<T>::storage_contracts(&self.geth, changes));
        contracts.into_iter().collect()
    }

    fn state_diff(
        &self,
        changes: BundleState,
        parent: &dyn StorageSlots,
    ) -> Result<BlockStorageDiff> {
        OutputFormat::<T>::state_diff(&self.geth, changes, parent)
    }
}
