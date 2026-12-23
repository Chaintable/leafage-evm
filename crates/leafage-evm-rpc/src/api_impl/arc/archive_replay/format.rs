//! How the Arc Writer writes a block down, which is a reth node with its own tracer.

use super::{
    convert,
    inspector::ArcEventInspector,
    state_diff::{get_storage_contracts_from_bundle, get_storage_diffs_from_bundle},
};
use crate::pipeline::{
    chain::StorageSlots,
    replay::OutputFormat,
    types::{BlockFile, PipelineTransaction},
};
use alloy::{
    consensus::{Transaction as _, TxEnvelope},
    primitives::Address,
};
use anyhow::{ensure, Error, Result};
use evm2::{block::BundleState, interpreter::opcode::OpCode, OpcodeSet, TxResult};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use leafage_evm_chains::arc::{ArcEvmTypes, ArcInspector};
use leafage_evm_types::BlockStorageDiff;

#[derive(Default)]
pub(crate) struct ArcFormat {
    /// Block-wide index of the next surviving log.
    log_index: usize,
}

impl OutputFormat<ArcEvmTypes> for ArcFormat {
    type Inspector = ArcInspector<(TracingInspector, ArcEventInspector)>;

    const DEDUPLICATE_GENESIS_CODE: bool = false;

    fn inspector(&self) -> Self::Inspector {
        let mut config = TracingInspectorConfig::default_parity()
            .set_steps(true)
            .set_record_logs(true);
        config.record_opcodes_filter = Some(OpcodeSet::from_iter([OpCode::SSTORE.get()]));
        ArcInspector::new((TracingInspector::new(config), ArcEventInspector::default()))
    }

    fn add_transaction(
        &mut self,
        file: &mut BlockFile,
        mut tx: PipelineTransaction,
        envelope: &TxEnvelope,
        result: &TxResult<ArcEvmTypes>,
        inspector: Option<Self::Inspector>,
    ) -> Result<()> {
        if let Some(inspector) = inspector {
            let (tracer, events) = inspector.into_inner();
            let captured = events.into_captured();
            ensure!(
                captured.successful_logs() == result.logs,
                "transaction {} captured logs differ from execution",
                envelope.tx_hash()
            );
            let converted = convert::build_debank_traces(
                *envelope.tx_hash(),
                tracer.into_traces().into_nodes(),
                captured,
                &mut self.log_index,
            )
            .map_err(Error::msg)?;
            convert::validate_transaction_classification(
                result.status,
                &converted.0,
                &converted.1,
                &converted.2,
                &converted.3,
            )
            .map_err(Error::msg)?;
            convert::append(file, converted);
        }
        // Writer uses the transaction trait accessors for every transaction type.
        tx.max_fee_per_gas = envelope.max_fee_per_gas();
        tx.max_priority_fee_per_gas = envelope.max_priority_fee_per_gas().unwrap_or_default();
        file.txs.push(tx);
        Ok(())
    }

    fn storage_contracts(&self, changes: &BundleState) -> Vec<Address> {
        get_storage_contracts_from_bundle(changes)
    }

    fn state_diff(&self, changes: BundleState, _: &dyn StorageSlots) -> Result<BlockStorageDiff> {
        get_storage_diffs_from_bundle(changes)
    }
}
