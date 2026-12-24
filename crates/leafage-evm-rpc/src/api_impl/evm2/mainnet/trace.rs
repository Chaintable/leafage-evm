//! Ethereum mainnet's block rules for the shared replay, used by
//! `trace_debankBlock` (see [`crate::pipeline::rpc`]).
//!
//! The rules around the transactions are evm2's own: the DAO fork drain and
//! the EIP-2935 and EIP-4788 system calls before them; block and ommer
//! rewards, withdrawals and the EIP-7685 request system calls after them.
//! Like go-ethereum, the pipeline tracer only sees the transactions: system
//! calls have no transaction, so they leave no traces or events, while their
//! state changes are part of the state diff.

use crate::pipeline::blocks::FetchedBlock;
use crate::pipeline::evm2::GethFormat;
use crate::pipeline::genesis::GenesisOptions;
use crate::pipeline::replay::{
    ethereum_transaction, verify_receipts_root, BlockRun, ExecutedTransactions, ReplayChain,
};
use alloy::consensus::{proofs::calculate_withdrawals_root, transaction::Recovered, TxReceipt};
use alloy::eips::{eip4895::Withdrawal, eip7685::Requests, BlobScheduleBlobParams};
use alloy::primitives::{Address, Bloom, U256};
use alloy::rpc::types::{Header, Transaction};
use alloy_hardforks::{EthereumChainHardforks, EthereumHardfork, EthereumHardforks};
use anyhow::{anyhow, ensure, Result};
use evm2::block::ethereum::execution::{
    base_block_reward, block_requests_from_receipts, dao_fork_state_changes,
    post_block_balance_state_changes, post_execution_system_call_state_changes,
    pre_execution_system_call_state_changes, BlockExecutionContext, BlockSystemCalls,
};
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
use evm2::evm::DynDatabase;
use evm2::{BaseEvmTypes, Evm, Precompiles, SpecId, Version};
use leafage_evm_chains::eth::mainnet::{
    eth_mainnet_blob_params_at, eth_mainnet_blob_schedule, eth_mainnet_genesis_alloc,
    ETH_MAINNET_CHAIN_ID,
};
use std::sync::LazyLock;

static FORKS: LazyLock<EthereumChainHardforks> = LazyLock::new(EthereumChainHardforks::mainnet);
static BLOBS: LazyLock<BlobScheduleBlobParams> = LazyLock::new(eth_mainnet_blob_schedule);

#[derive(Clone)]
pub(crate) struct EthPipeline;

/// The rules of the block at `number` and `timestamp`.
fn spec_at(number: u64, timestamp: u64) -> SpecId {
    let forks = &*FORKS;
    if forks.is_amsterdam_active_at_timestamp(timestamp) {
        SpecId::AMSTERDAM
    } else if forks.is_osaka_active_at_timestamp(timestamp) {
        SpecId::OSAKA
    } else if forks.is_prague_active_at_timestamp(timestamp) {
        SpecId::PRAGUE
    } else if forks.is_cancun_active_at_timestamp(timestamp) {
        SpecId::CANCUN
    } else if forks.is_shanghai_active_at_timestamp(timestamp) {
        SpecId::SHANGHAI
    } else if forks.is_paris_active_at_block(number) {
        SpecId::MERGE
    } else if forks.is_london_active_at_block(number) {
        SpecId::LONDON
    } else if forks.is_berlin_active_at_block(number) {
        SpecId::BERLIN
    } else if forks.is_istanbul_active_at_block(number) {
        SpecId::ISTANBUL
    } else if forks.is_petersburg_active_at_block(number) {
        SpecId::PETERSBURG
    } else if forks.is_byzantium_active_at_block(number) {
        SpecId::BYZANTIUM
    } else if forks.is_spurious_dragon_active_at_block(number) {
        SpecId::SPURIOUS_DRAGON
    } else if forks.is_tangerine_whistle_active_at_block(number) {
        SpecId::TANGERINE
    } else if forks.is_homestead_active_at_block(number) {
        SpecId::HOMESTEAD
    } else {
        SpecId::FRONTIER
    }
}

fn block_context(block: &FetchedBlock, spec: SpecId) -> BlockExecutionContext<'_> {
    let header = &block.block.header;
    BlockExecutionContext {
        system_calls: BlockSystemCalls {
            parent_hash: header.parent_hash,
            parent_beacon_block_root: header.parent_beacon_block_root,
        },
        ommers: Some(&block.ommers),
        withdrawals: (block.block.withdrawals.as_ref())
            .filter(|_| spec.enables(SpecId::SHANGHAI))
            .map(|withdrawals| withdrawals.as_slice()),
        // Mainnet's.
        deposit_contract_address: None,
    }
}

/// The fields of the header must be those its hash commits to: the upstream only claims the hash.
fn verify_header(header: &Header) -> Result<()> {
    let hash = header.inner.hash_slow();
    ensure!(
        hash == header.hash,
        "block {} header hashes to {hash}, not {}",
        header.number,
        header.hash
    );
    Ok(())
}

fn verify_withdrawals(header: &Header, withdrawals: Option<&[Withdrawal]>) -> Result<()> {
    let root = withdrawals.map(calculate_withdrawals_root);
    ensure!(
        root.is_some() && root == header.withdrawals_root,
        "block {} withdrawalsRoot: withdrawals {root:?}, header {:?}",
        header.number,
        header.withdrawals_root
    );
    Ok(())
}

impl ReplayChain for EthPipeline {
    type Evm = BaseEvmTypes;
    type Format = GethFormat;

    fn evm<'a>(&self, header: &Header, db: impl DynDatabase + 'a) -> Evm<'a, BaseEvmTypes> {
        let spec = spec_at(header.number, header.timestamp);
        let mut version = Version::new(spec);
        version.chain_id = ETH_MAINNET_CHAIN_ID;
        let blob_params = eth_mainnet_blob_params_at(&*FORKS, &BLOBS, header.timestamp);
        let mut block_env = BlockEnvExt {
            number: U256::from(header.number),
            beneficiary: header.beneficiary,
            timestamp: U256::from(header.timestamp),
            gas_limit: U256::from(header.gas_limit),
            basefee: U256::from(header.base_fee_per_gas.unwrap_or_default()),
            difficulty: header.difficulty,
            prevrandao: header.mix_hash.into(),
            ..Default::default()
        };
        if let Some(params) = blob_params {
            let excess = header.excess_blob_gas.unwrap_or_default();
            block_env.blob_basefee = U256::from(params.calc_blob_fee(excess));
        }
        Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block_env,
            ethereum_tx_registry(spec),
            db,
            Precompiles::base(spec),
        )
    }

    fn transaction(
        &self,
        header: &Header,
        tx: &Transaction,
        gas_used: u64,
    ) -> Result<Recovered<TxEnvelope>> {
        ethereum_transaction(header, tx, gas_used)
    }

    fn before_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<()> {
        let header = run.header();
        verify_header(header)?;
        let number = header.number;
        let spec = run.evm.spec_id();
        let context = block_context(run.block, spec);
        if spec.enables(SpecId::SHANGHAI) {
            verify_withdrawals(header, context.withdrawals)?;
        }
        if FORKS
            .ethereum_fork_activation(EthereumHardfork::Dao)
            .transitions_at_block(number)
        {
            dao_fork_state_changes(&mut run.evm, &mut run.state, false, &mut |_| {})
                .map_err(|err| anyhow!("block {number} DAO fork: {err}"))?;
        }
        pre_execution_system_call_state_changes(
            &mut run.evm,
            &mut run.state,
            false,
            &mut |_| {},
            spec,
            number,
            context,
        )
        .map_err(|err| anyhow!("block {number} system calls: {err}"))
    }

    fn after_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<Option<Requests>> {
        let header = run.header();
        let number = header.number;
        let failed = |err| anyhow!("block {number} finalization: {err}");
        let spec = run.evm.spec_id();
        let context = block_context(run.block, spec);
        let mut requests =
            block_requests_from_receipts(spec, context, &run.executed.receipts).map_err(failed)?;
        post_block_balance_state_changes(
            &mut run.evm,
            &mut run.state,
            false,
            &mut |_| {},
            spec,
            base_block_reward(&*FORKS, number),
            number,
            header.beneficiary,
            context.ommers,
            context.withdrawals,
        )
        .map_err(failed)?;
        post_execution_system_call_state_changes(
            &mut run.evm,
            &mut run.state,
            false,
            &mut |_| {},
            spec,
            &mut requests,
        )
        .map_err(failed)?;
        Ok(spec.enables(SpecId::PRAGUE).then_some(requests))
    }

    /// Receipts before Byzantium carry intermediate state roots, which the
    /// replay cannot compute, so only their logs bloom is checked.
    fn verify_receipts(&self, header: &Header, executed: &ExecutedTransactions) -> Result<()> {
        if FORKS.is_byzantium_active_at_block(header.number) {
            return verify_receipts_root(header, executed);
        }
        let bloom = executed
            .receipts
            .iter()
            .fold(Bloom::ZERO, |bloom, receipt| bloom | receipt.bloom());
        ensure!(
            bloom == header.logs_bloom,
            "block {}: replay logs bloom differs from the header",
            header.number
        );
        Ok(())
    }

    fn genesis(&self) -> (Vec<Address>, GenesisOptions<'static>) {
        (
            eth_mainnet_genesis_alloc().to_vec(),
            GenesisOptions::default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm2::THREAD_STACK_SIZE;
    use crate::pipeline::evm2::PipelineInspector;
    use crate::pipeline::replay::tests::Accounts;
    use alloy::consensus::TxLegacy;
    use alloy::primitives::{bytes, TxKind};
    use alloy::rpc::types::Block;
    use evm2::{bytecode::Bytecode, evm::DbRef, AccountInfo};

    /// Before EIP-150 a call passes on nearly all of its gas, so a contract that calls itself
    /// reaches the call depth limit within the gas of an old block.
    #[test]
    fn calls_nested_to_the_depth_limit_fit_the_thread_stack() {
        const CALLER: Address = Address::repeat_byte(1);
        const CONTRACT: Address = Address::repeat_byte(2);
        // CALL(gas - 1000, address(this), 0, 0, 0, 0, 0)
        let code = Bytecode::new_raw(bytes!("60006000600060006000306103e85a03f100"));
        let db = Accounts(
            [
                (CALLER, AccountInfo::default()),
                (CONTRACT, AccountInfo::default().with_code(code)),
            ]
            .into(),
        );
        let run = move |traces: bool| {
            let mut header: Header = Header::default();
            header.inner.number = 2_000_000;
            header.inner.gas_limit = 10_000_000;
            let mut evm = EthPipeline.evm(&header, DbRef::new(db.clone()));
            assert_eq!(evm.spec_id(), SpecId::HOMESTEAD);
            let tx = TxLegacy {
                gas_limit: 10_000_000,
                to: TxKind::Call(CONTRACT),
                ..Default::default()
            };
            let tx = Recovered::new_unchecked(TxEnvelope::Legacy(tx), CALLER);
            if !traces {
                assert!(evm.transact(&tx).unwrap().result().status);
                return;
            }
            let mut inspector = PipelineInspector::new();
            let outcome = evm.transact_with_inspector(&tx, &mut inspector);
            assert!(outcome.unwrap().result().status);
            let (traces, _) = inspector.into_traces();
            let depth = traces.nodes().iter().map(|node| node.trace.depth).max();
            assert!(depth >= Some(1024), "{depth:?}");
        };
        for traces in [false, true] {
            let run = run.clone();
            std::thread::Builder::new()
                .stack_size(THREAD_STACK_SIZE)
                .spawn(move || run(traces))
                .unwrap()
                .join()
                .unwrap();
        }
    }

    #[test]
    fn a_transaction_has_the_blob_limit_of_its_fork() {
        for (timestamp, limit) in [
            (1_710_338_135, 6), // Cancun
            (1_746_612_311, 9), // Prague
            (1_764_798_551, 6), // Osaka
        ] {
            let mut header: Header = Header::default();
            header.inner.number = 23_000_000;
            header.inner.timestamp = timestamp;
            let evm = EthPipeline.evm(&header, DbRef::new(Accounts::default()));
            assert_eq!(evm.version().max_blobs_per_tx, limit);
        }
    }

    #[test]
    fn a_header_must_have_the_hash_it_claims() {
        let mut header = Header::new(Default::default());
        assert!(verify_header(&header).is_ok());
        // Before Prague no header has one.
        header.inner.requests_hash = Some(Default::default());
        assert!(verify_header(&header).is_err());
    }

    #[test]
    fn withdrawals_count_from_shanghai_on_and_match_the_header() {
        let withdrawals = vec![Withdrawal {
            amount: 1,
            ..Default::default()
        }];
        let mut block = FetchedBlock {
            block: Block::default(),
            ommers: vec![],
        };
        block.block.withdrawals = Some(withdrawals.clone().into());
        assert!(block_context(&block, SpecId::MERGE).withdrawals.is_none());
        let context = block_context(&block, SpecId::SHANGHAI);
        assert_eq!(context.withdrawals, Some(withdrawals.as_slice()));

        let mut header = Header::default();
        assert!(verify_withdrawals(&header, None).is_err());
        header.withdrawals_root = Some(calculate_withdrawals_root(&withdrawals));
        assert!(verify_withdrawals(&header, None).is_err());
        assert!(verify_withdrawals(&header, Some(&[])).is_err());
        assert!(verify_withdrawals(&header, Some(&withdrawals)).is_ok());
    }
}
