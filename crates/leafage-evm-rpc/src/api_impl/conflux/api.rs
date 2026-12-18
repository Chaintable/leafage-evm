//! `--evm-type=conflux`: Conflux eSpace on the mainnet executor, with the
//! version of the executing epoch and the eSpace gas schedule and `BLOCKHASH`
//! (`leafage_evm_chains::conflux`).

use crate::api_impl::api_impl::NoneEvmCustomConfig;
use crate::api_impl::core::{ApiCore, CallExecutor, EvmExecutor, GasFeeHandler};
use crate::api_impl::mainnet::api::apply_blockhashes_contract_call;
use crate::api_impl::mainnet::evm::{
    create_main_evm_from_state, create_mainnet_txn_env, MainnetEvm, MainnetPrecompiles,
};
use crate::api_impl::ApiImpl;
use alloy::consensus::BlockHeader;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::conflux::{
    conflux_cfg_env, install_conflux_instructions, ConfluxHardfork, CONFLUX_ESPACE_MAINNET_CHAIN_ID,
};
use leafage_evm_types::{BlockEnv, BlockInfo, CallRequest, CfgEnv, MainnetSpecId};
use revm::context::result::{EVMError, ExecutionResult, HaltReason, InvalidTransaction};
use revm::context::TxEnv;
use revm::inspector::NoOpInspector;
use revm::primitives::hardfork::SpecId;
use revm::{DatabaseCommit, DatabaseRef, InspectCommitEvm};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::fmt::Debug;

type ConfluxApiImpl<DB> = ApiImpl<DB, ConfluxHardfork, NoneEvmCustomConfig>;

/// The rules of the executing block: on eSpace mainnet those of its epoch's
/// version, on any other chain id those of the configured version.
fn block_cfg(cfg: &CfgEnv<ConfluxHardfork>, block_env: &BlockEnv) -> CfgEnv<MainnetSpecId> {
    let fork = if cfg.chain_id == CONFLUX_ESPACE_MAINNET_CHAIN_ID {
        ConfluxHardfork::mainnet_at(block_env.number.saturating_to())
    } else {
        cfg.spec
    };
    conflux_cfg_env(cfg.clone(), fork)
}

fn conflux_evm<StateDB: DatabaseRef, INSP>(
    cfg: &CfgEnv<ConfluxHardfork>,
    block_env: &BlockEnv,
    state: StateDB,
    inspector: INSP,
) -> MainnetEvm<StateDB, INSP, MainnetPrecompiles> {
    let mut evm = create_main_evm_from_state(
        block_env.clone(),
        block_cfg(cfg, block_env),
        state,
        inspector,
    );
    install_conflux_instructions(&mut evm.instruction);
    evm
}

impl<DB> GasFeeHandler for ConfluxApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Tx = TxEnv;

    /// eSpace has no EIP-7825 cap: conflux-rust's pool admits a transaction up
    /// to half the block gas limit, and the block gas limit is applied anyway.
    fn consensus_tx_gas_limit_cap(&self, _spec: SpecId, _block_env: &BlockEnv) -> u64 {
        u64::MAX
    }
}

impl<DB> EvmExecutor for ConfluxApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Tx = TxEnv;
    type TransactionError = InvalidTransaction;
    type EvmHaltReason = HaltReason;

    fn create_txn_env<StateDB: DatabaseRef>(
        &self,
        _block: &BlockInfo,
        block_env: &BlockEnv,
        request: CallRequest,
        db: StateDB,
        chain_id: u64,
    ) -> RpcResult<Self::Tx> {
        let cfg = block_cfg(&self.evm_cfg.cfg, block_env);
        create_mainnet_txn_env(block_env, cfg, request, db, chain_id)
    }

    fn transact<StateDB: DatabaseRef>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    > {
        let mut evm = conflux_evm(&self.evm_cfg.cfg, block_env, state, NoOpInspector {});
        leafage_evm_chains::transact_main_read_only(&mut evm, tx)
    }

    /// Keeps one EVM for the whole run, so its frame stack, instruction table
    /// and precompile set are built once instead of per call.
    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        f: impl FnOnce(&mut CallExecutor<'_, Self, StateDB>) -> R,
    ) -> R
    where
        StateDB: DatabaseRef + Debug + Clone,
        StateDB::Error: Sync + Send + 'static,
    {
        let mut evm = conflux_evm(&self.evm_cfg.cfg, block_env, state, NoOpInspector {});
        f(&mut |tx| leafage_evm_chains::transact_main_read_only(&mut evm, tx))
    }

    fn apply_pre_execution_changes<StateDB>(
        &self,
        header: impl BlockHeader,
        block_env: &BlockEnv,
        state: &mut StateDB,
    ) -> RpcResult<()>
    where
        StateDB: DatabaseCommit + DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        let cfg = block_cfg(&self.evm_cfg.cfg, block_env);
        apply_blockhashes_contract_call(&cfg, header.parent_hash(), block_env, state)
    }

    fn inspect_tx_commit<
        StateDB: DatabaseRef + DatabaseCommit,
        R,
        F: FnOnce(TracingInspector) -> R,
    >(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Self::Tx,
    ) -> Result<
        (ExecutionResult<Self::EvmHaltReason>, R),
        EVMError<StateDB::Error, Self::TransactionError>,
    > {
        let mut inspector = TracingInspector::new(inspector_cfg);
        let mut evm = conflux_evm(&self.evm_cfg.cfg, block_env, state, &mut inspector);
        evm.inspect_tx_commit(tx)
            .map(|res| (res, inspector_collect(inspector)))
    }
}

impl<DB> ApiCore for ConfluxApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_chains::conflux::{EPOCH_HASH_HISTORY, V3_0_EPOCH, V3_1_EPOCH};
    use revm::bytecode::Bytecode;
    use revm::database::InMemoryDB;
    use revm::primitives::{Address, Bytes, TxKind, U256};
    use revm::state::AccountInfo;

    fn api(chain_id: u64) -> ConfluxApiImpl<()> {
        let mut cfg = CfgEnv::<ConfluxHardfork>::default();
        cfg.chain_id = chain_id;
        ConfluxApiImpl::<()>::new(
            (),
            cfg,
            None,
            None,
            None,
            None,
            false,
            false,
            String::new(),
            100,
            None,
            None,
            None,
        )
    }

    fn block(number: u64) -> BlockEnv {
        BlockEnv {
            number: U256::from(number),
            gas_limit: 30_000_000,
            ..Default::default()
        }
    }

    /// Runs `code` as the callee of a plain call and returns the gas used and
    /// the first output word.
    fn run(api: &ConfluxApiImpl<()>, block_env: &BlockEnv, code: Vec<u8>) -> (u64, U256) {
        let contract = Address::repeat_byte(0x42);
        let mut state = InMemoryDB::default();
        state.insert_account_info(
            contract,
            AccountInfo::from_bytecode(Bytecode::new_raw(Bytes::from(code))),
        );
        let tx = TxEnv {
            caller: Address::repeat_byte(0x11),
            kind: TxKind::Call(contract),
            gas_limit: 1_000_000,
            chain_id: Some(api.evm_cfg.cfg.chain_id),
            ..Default::default()
        };
        let result = api.transact(block_env, &state, tx).expect("transact");
        assert!(result.is_success(), "{result:?}");
        let output = result.output().cloned().unwrap_or_default();
        let word = U256::from_be_slice(output.get(..32).unwrap_or_default());
        (result.tx_gas_used(), word)
    }

    #[test]
    fn mainnet_follows_the_epoch_and_other_chains_the_configured_version() {
        for (epoch, spec) in [
            (V3_0_EPOCH, MainnetSpecId::PRAGUE),
            (V3_1_EPOCH - 1, MainnetSpecId::PRAGUE),
            (V3_1_EPOCH, MainnetSpecId::OSAKA),
        ] {
            let cfg = block_cfg(
                &api(CONFLUX_ESPACE_MAINNET_CHAIN_ID).evm_cfg.cfg,
                &block(epoch),
            );
            assert_eq!(cfg.spec, spec, "epoch {epoch}");
        }
        let testnet = block_cfg(&api(71).evm_cfg.cfg, &block(V3_0_EPOCH));
        assert_eq!(testnet.spec, MainnetSpecId::OSAKA);
        assert_eq!(testnet.gas_params.new_account_cost(true, true), 50_000);
    }

    #[test]
    fn sstore_of_a_new_slot_costs_twice_ethereum() {
        // SSTORE(0, 1)
        let code = vec![0x60, 0x01, 0x60, 0x00, 0x55, 0x00];
        let api = api(CONFLUX_ESPACE_MAINNET_CHAIN_ID);
        for epoch in [V3_0_EPOCH, V3_1_EPOCH] {
            let (gas, _) = run(&api, &block(epoch), code.clone());
            // Intrinsic, two pushes, cold slot, 2 × 20000.
            assert_eq!(gas, 21_000 + 3 + 3 + 2_100 + 40_000, "epoch {epoch}");
        }
    }

    #[test]
    fn blockhash_serves_65536_epochs() {
        let api = api(CONFLUX_ESPACE_MAINNET_CHAIN_ID);
        let current = V3_1_EPOCH + 100_000;
        let block_env = block(current);
        let hash_of = |number: u64| {
            let hash = InMemoryDB::default().block_hash_ref(number).unwrap();
            U256::from_be_bytes(hash.0)
        };
        let push32 = |number: U256| {
            let mut code = vec![0x7f];
            code.extend_from_slice(&number.to_be_bytes::<32>());
            code
        };
        for (number, hash, gas) in [
            // The executing epoch's slot still holds the hash 65536 epochs back.
            (
                U256::from(current),
                hash_of(current - EPOCH_HASH_HISTORY),
                100,
            ),
            (U256::from(current - 1), hash_of(current - 1), 100),
            (U256::from(current - 256), hash_of(current - 256), 100),
            (U256::from(current - 257), hash_of(current - 257), 2_100),
            (
                U256::from(current - 65_535),
                hash_of(current - 65_535),
                2_100,
            ),
            (U256::from(current - 65_536), U256::ZERO, 100),
            (U256::from(current + 1), U256::ZERO, 100),
            (U256::MAX, U256::ZERO, 100),
        ] {
            // mstore(0, blockhash(number)); return(0, 32)
            let mut value = push32(number);
            value.extend_from_slice(&[0x40, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
            assert_eq!(run(&api, &block_env, value).1, hash, "value of {number}");

            // gas; pop(blockhash(number)); gas; sub: BLOCKHASH plus 7 for
            // PUSH32, POP and the second GAS.
            let mut cost = vec![0x5a];
            cost.extend(push32(number));
            cost.extend_from_slice(&[
                0x40, 0x50, 0x5a, 0x90, 0x03, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
            ]);
            assert_eq!(
                run(&api, &block_env, cost).1,
                U256::from(gas + 7),
                "gas of {number}"
            );
        }
    }

    /// A multicall's calls run on one EVM give the same results as a fresh
    /// EVM per call.
    #[test]
    fn call_executor_matches_per_call_transact() {
        use crate::api_impl::core::call_executor_test::assert_matches_transact;

        let block_env = BlockEnv {
            basefee: 3,
            beneficiary: Address::repeat_byte(0xbb),
            ..block(V3_1_EPOCH)
        };
        assert_matches_transact(&api(CONFLUX_ESPACE_MAINNET_CHAIN_ID), &block_env, |tx| {
            TxEnv {
                chain_id: Some(CONFLUX_ESPACE_MAINNET_CHAIN_ID),
                ..tx
            }
        });
    }
}
