//! Arc mainnet's block rules for the shared replay.

use super::{block, format::ArcFormat, genesis};
use crate::pipeline::{
    genesis::GenesisOptions,
    replay::{ethereum_transaction, BlockRun, ReplayChain},
};
use alloy::{
    consensus::transaction::Recovered,
    eips::{eip7685::Requests, eip7840::BlobParams},
    primitives::{Address, U256},
    rpc::types::{Header, Transaction},
};
use anyhow::{ensure, Result};
use evm2::{env::BlockEnvExt, ethereum::TxEnvelope, evm::DynDatabase, Evm, SpecId, Version};
use leafage_evm_chains::arc::{
    arc_execution_config, arc_tx_registry, new_arc_evm, ArcChainConfig, ArcEvmTypes, ArcPrecompiles,
};

#[derive(Clone)]
pub(crate) struct ArcPipeline;

impl ReplayChain for ArcPipeline {
    type Evm = ArcEvmTypes;
    type Format = ArcFormat;

    fn evm<'a>(&self, header: &Header, db: impl DynDatabase + 'a) -> Evm<'a, ArcEvmTypes> {
        let chain_config = ArcChainConfig::mainnet();
        let hardfork_flags = chain_config
            .hardforks()
            .flags_at(header.number, header.timestamp);
        let mut version = Version::new(SpecId::from(hardfork_flags));
        version.chain_id = chain_config.chain_id();
        let block_env = BlockEnvExt {
            number: U256::from(header.number),
            beneficiary: header.beneficiary,
            timestamp: U256::from(header.timestamp),
            gas_limit: U256::from(header.gas_limit),
            basefee: U256::from(header.base_fee_per_gas.unwrap_or_default()),
            difficulty: header.difficulty,
            prevrandao: header.mix_hash.into(),
            blob_basefee: U256::from(
                BlobParams::osaka().calc_blob_fee(header.excess_blob_gas.unwrap_or_default()),
            ),
            ..Default::default()
        };
        new_arc_evm(
            hardfork_flags,
            arc_execution_config(hardfork_flags, version),
            block_env,
            arc_tx_registry(),
            db,
            ArcPrecompiles::new(hardfork_flags),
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
        ensure!(
            run.block.ommers.is_empty(),
            "Arc blocks cannot contain ommers"
        );
        let header = run.header();
        // `evm` took a missing one as zero.
        ensure!(
            header.excess_blob_gas.is_some(),
            "block {} has no excessBlobGas",
            header.number
        );
        block::before(&mut run.evm, &mut run.state, header)
    }

    fn after_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<Option<Requests>> {
        let header = run.header();
        block::after(&mut run.evm, &mut run.state, header, run.executed.gas_used)?;
        Ok(None)
    }

    fn genesis(&self) -> (Vec<Address>, GenesisOptions<'static>) {
        genesis::alloc()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{
        blocks::FetchedBlock,
        chain::{ChainReplay, PipelineChain, ReplayOptions},
        replay::{tests::Accounts, ArchiveState, ReplayBlock, Replayer},
        types::addr_hex,
    };
    use alloy::rlp::Decodable;
    use alloy::{
        consensus::{Signed, TxLegacy},
        primitives::{bytes, Bytes, Signature, TxKind, B256},
        rpc::types::{Block as RpcBlock, BlockTransactions, TransactionInfo},
    };
    use evm2::{bytecode::Bytecode, AccountInfo};
    use leafage_evm_storage::{BlockContext, Evm2State, EvmStorageRead, StateDB};
    use leafage_evm_types::{BlockId, BlockInfo, BlockStorageDiff};
    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    fn state() -> Accounts {
        Accounts(BTreeMap::from([(
            alloy::primitives::address!("1800000000000000000000000000000000000002"),
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        )]))
    }

    fn options(traces: bool) -> ReplayOptions {
        ReplayOptions {
            strict: true,
            check_state: false,
            state_diff: true,
            traces,
        }
    }

    fn empty_block() -> ReplayBlock<Accounts> {
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.number = 1;
        block.header.gas_limit = 30_000_000;
        block.header.base_fee_per_gas = Some(1);
        block.header.extra_data = 1u64.to_be_bytes().to_vec().into();
        block.header.excess_blob_gas = Some(0);
        block.header.receipts_root = alloy::consensus::constants::EMPTY_ROOT_HASH;
        block.header.state_root = B256::repeat_byte(1);
        block.transactions = BlockTransactions::Full(vec![]);
        ReplayBlock {
            parent: Header::default(),
            post_state: ArchiveState::new(|| anyhow::bail!("no post-state")),
            post_slots: Box::new(Accounts::default()),
            parent_state: Box::new(Accounts::default()),
            block: FetchedBlock {
                block,
                ommers: vec![],
            },
        }
    }

    #[test]
    fn gas_and_receipt_errors_precede_extra_data_errors() {
        for gas_mismatch in [true, false] {
            let mut block = empty_block();
            block.block.block.header.extra_data = Bytes::new();
            if gas_mismatch {
                block.block.block.header.gas_used = 1;
            } else {
                block.block.block.header.receipts_root = B256::ZERO;
            }
            let mut replay = Replayer::new(ArcPipeline, state(), options(true));
            let message = replay.replay(block).err().unwrap().to_string();
            assert!(
                message.contains(if gas_mismatch {
                    "gasUsed: replay"
                } else {
                    "receiptsRoot: replay"
                }),
                "{message}"
            );
            assert!(!message.contains("extraData"), "{message}");
        }
    }

    #[test]
    fn a_header_must_have_excess_blob_gas() {
        let mut block = empty_block();
        block.block.block.header.excess_blob_gas = None;
        let mut replay = Replayer::new(ArcPipeline, state(), options(true));
        let message = replay.replay(block).err().unwrap().to_string();
        assert!(message.contains("no excessBlobGas"), "{message}");
    }

    /// The Writer lists no slot that was zero before the block and is zero after it, also of a
    /// contract that was destroyed in the block and created again.
    #[test]
    fn a_recreated_contract_lists_only_slots_that_changed() {
        const SENDER: Address = Address::repeat_byte(1);
        const FACTORY: Address = Address::repeat_byte(2);
        // The contract destroys itself when called without data, and otherwise stores the data in
        // slot 0.
        let initcode = bytes!("6b3660065733ff5b5f355f55005f52600c6014f3");
        // Creates it with CREATE2, and calls it without data if there is calldata.
        let factory = [
            &[0x73][..],
            initcode.as_ref(),
            &bytes!("5f525f6014600c5ff536602357005b5f5f5f5f5f855af100"),
        ]
        .concat();
        let contract = FACTORY.create2_from_code(B256::ZERO, &initcode);
        let one = B256::with_last_byte(1);
        for (last, listed) in [(B256::ZERO, false), (one, true)] {
            let mut accounts = state();
            let code = Bytecode::new_raw(factory.clone().into());
            accounts.0.extend([
                (
                    SENDER,
                    AccountInfo::default().with_balance(U256::from(10).pow(U256::from(18))),
                ),
                (
                    FACTORY,
                    AccountInfo::default().with_nonce(1).with_code(code),
                ),
            ]);
            let calls: [(Address, Bytes); 4] = [
                (FACTORY, Bytes::from([1])),
                (FACTORY, Bytes::new()),
                (contract, one.into()),
                (contract, last.into()),
            ];
            let mut block = empty_block();
            let txs = calls.into_iter().zip(0..).map(|((to, input), nonce)| {
                let tx = TxLegacy {
                    nonce,
                    gas_price: 1,
                    gas_limit: 1_000_000,
                    to: TxKind::Call(to),
                    input,
                    ..Default::default()
                };
                let tx = Signed::new_unhashed(tx, Signature::test_signature());
                Transaction::from_transaction(
                    Recovered::new_unchecked(tx.into(), SENDER),
                    TransactionInfo::default(),
                )
            });
            block.block.block.transactions = BlockTransactions::Full(txs.collect());
            // The header has no transactions.
            let mut options = options(true);
            options.strict = false;
            let output = Replayer::new(ArcPipeline, accounts, options)
                .replay(block)
                .unwrap();
            assert!(output.block_file.txs.iter().all(|tx| tx.status));
            let diff = BlockStorageDiff::decode(&mut output.state_diff.unwrap().as_ref()).unwrap();
            let address = alloy::primitives::keccak256(contract);
            assert!(diff.new_accounts.iter().any(|new| new.address == address));
            let slots = diff.storage_diffs.iter().any(|new| new.address == address);
            assert_eq!(slots, listed);
            let contracts = &output.block_file.storage_contracts;
            assert_eq!(contracts.contains(&addr_hex(&contract)), listed);
        }
    }

    #[test]
    fn no_traces_omits_storage_contracts_but_keeps_system_state_diff() {
        let mut replay = Replayer::new(ArcPipeline, state(), options(true));
        let traced = replay.replay(empty_block()).unwrap();
        let mut replay = Replayer::new(ArcPipeline, state(), options(false));
        let plain = replay.replay(empty_block()).unwrap();
        assert!(!traced.block_file.storage_contracts.is_empty());
        assert!(plain.block_file.storage_contracts.is_empty());
        assert!(plain.block_file.traces.is_empty());
        assert!(plain.block_file.events.is_empty());
        assert_eq!(plain.state_diff, traced.state_diff);
        assert!(plain
            .state_diff
            .as_ref()
            .is_some_and(|diff| !diff.is_empty()));
        assert_eq!(
            plain.block_file.validation_hash(),
            traced.block_file.validation_hash()
        );
    }

    #[test]
    fn post_state_is_required_only_for_state_verification() {
        let mut replay = Replayer::new(ArcPipeline, state(), options(false));
        assert!(replay.replay(empty_block()).is_ok());
        let mut checked = options(false);
        checked.check_state = true;
        let mut replay = Replayer::new(ArcPipeline, state(), checked);
        let err = replay.replay(empty_block()).err().unwrap();
        assert!(format!("{err:#}").ends_with("no post-state"), "{err:#}");
    }

    #[derive(Debug, thiserror::Error)]
    #[error("post-state unavailable")]
    struct ReadError;
    impl revm::database_interface::DBErrorMarker for ReadError {}

    #[derive(Clone, Debug)]
    struct TestState;

    impl StateDB<Evm2State> for TestState {
        type Error = ReadError;
        fn basic(&self, _: B256) -> Result<Option<AccountInfo>, ReadError> {
            Ok(Some(AccountInfo {
                nonce: 1,
                ..Default::default()
            }))
        }
        fn code_by_hash(&self, _: B256) -> Result<Bytecode, ReadError> {
            Ok(Bytecode::default())
        }
        fn storage(&self, _: B256, _: B256) -> Result<U256, ReadError> {
            Ok(U256::ZERO)
        }
        fn block_hash(&self, _: u64) -> Result<B256, ReadError> {
            Ok(B256::ZERO)
        }
    }

    impl BlockContext for TestState {
        type Error = ReadError;
        fn block_info(&self) -> Result<BlockInfo, ReadError> {
            Err(ReadError)
        }
        fn state_diff(&self) -> Result<BlockStorageDiff, ReadError> {
            Err(ReadError)
        }
    }

    struct TestStorage(AtomicUsize);

    impl EvmStorageRead<Evm2State> for TestStorage {
        type Error = ReadError;
        type StateDB = TestState;
        fn state_at(&self, block: BlockId) -> Result<Option<TestState>, ReadError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            if block == BlockId::Hash(B256::repeat_byte(9).into()) {
                return Err(ReadError);
            }
            Ok(Some(TestState))
        }
    }

    #[test]
    fn disabled_state_check_does_not_open_post_state() {
        for check_state in [false, true] {
            let db = Arc::new(TestStorage(AtomicUsize::new(0)));
            let mut parent = BlockInfo::default();
            parent.header.hash = B256::repeat_byte(8);
            let options = ReplayOptions {
                strict: true,
                check_state,
                state_diff: true,
                traces: false,
            };
            let mut replay = ArcPipeline.start(&db, &parent, options).unwrap();
            let mut block: RpcBlock = Default::default();
            block.header.number = 1;
            block.header.hash = B256::repeat_byte(9);
            block.header.gas_limit = 30_000_000;
            block.header.base_fee_per_gas = Some(1);
            block.header.extra_data = 1u64.to_be_bytes().to_vec().into();
            block.header.excess_blob_gas = Some(0);
            block.header.receipts_root = alloy::consensus::constants::EMPTY_ROOT_HASH;
            block.transactions = alloy::rpc::types::BlockTransactions::Full(vec![]);
            let mut info = BlockInfo::default();
            info.header = block.header.clone();
            let result = replay.replay(
                &info,
                FetchedBlock {
                    block,
                    ommers: vec![],
                },
            );
            if check_state {
                let err = format!("{:#}", result.err().unwrap());
                assert!(err.contains("post-state unavailable"), "{err}");
                assert_eq!(db.0.load(Ordering::Relaxed), 2);
            } else {
                assert!(result.is_ok());
                assert_eq!(db.0.load(Ordering::Relaxed), 1);
            }
        }
    }
}
