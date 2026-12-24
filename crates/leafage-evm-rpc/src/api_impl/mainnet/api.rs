use super::{spec_at, APERTUM_CHAIN_ID};
use crate::api_impl::core::{
    ApiCore, CallExecutor, EvmExecutor, GasFeeHandler, GetHaltReason, GetTransactionError,
    ToJsonRpcError, TxSetter,
};
use crate::api_impl::mainnet::evm::{create_main_evm_from_state, create_mainnet_txn_env};
use crate::api_impl::ApiImpl;
use crate::error::rpc_error_with_code;
use alloy::consensus::BlockHeader;
use alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS;
use alloy::primitives::U256;
use alloy_evm::eth::spec::EthSpec;
use jsonrpsee::core::RpcResult;
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode, MainnetSpecId, H256};
use revm::context::result::{EVMError, HaltReason, InvalidTransaction};
use revm::context::{result::ExecutionResult, BlockEnv, CfgEnv, TxEnv};
use revm::inspector::NoOpInspector;
use revm::primitives::{eip7825, hardfork::SpecId};
use revm::InspectCommitEvm;
use revm::SystemCallEvm;
use revm::{DatabaseCommit, DatabaseRef};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::fmt::Debug;

pub(crate) type MainnetApiImpl<DB> = ApiImpl<DB, MainnetSpecId, EthSpec>;

// EIP-8037 caps total gas separately from the EIP-7825 execution budget.
const TX_MAX_TOTAL_GAS_LIMIT: u64 = u32::MAX as u64;

const APERTUM_SHANGHAI_TIMESTAMP: u64 = 1_709_740_800;
const APERTUM_CANCUN_TIMESTAMP: u64 = 1_734_368_400;

pub(super) fn cfg_for_block(
    cfg: &CfgEnv<MainnetSpecId>,
    block_env: &BlockEnv,
    forks: Option<&EthSpec>,
) -> CfgEnv<MainnetSpecId> {
    let spec = if let Some(forks) = forks {
        spec_at(forks, block_env.timestamp, block_env.number)
    } else if cfg.chain_id != APERTUM_CHAIN_ID {
        return cfg.clone();
    } else if block_env.timestamp >= U256::from(APERTUM_CANCUN_TIMESTAMP) {
        MainnetSpecId::CANCUN
    } else if block_env.timestamp >= U256::from(APERTUM_SHANGHAI_TIMESTAMP) {
        MainnetSpecId::SHANGHAI
    } else {
        MainnetSpecId::LONDON
    };
    let mut cfg = cfg.clone();
    if spec != cfg.spec {
        cfg.set_spec_and_mainnet_gas_params(spec);
        // revm's setter enables these flags on upgrade but leaves them set on downgrade.
        cfg.enable_amsterdam_eip2780 = spec.is_enabled_in(SpecId::AMSTERDAM);
        cfg.enable_amsterdam_eip8037 = cfg.enable_amsterdam_eip2780;
    }
    cfg
}

impl<DB> MainnetApiImpl<DB> {
    fn block_cfg(&self, block: &BlockEnv) -> CfgEnv<SpecId> {
        cfg_for_block(&self.evm_cfg.cfg, block, self.evm_cfg.custom_cfg.as_ref())
    }

    fn execution_env(&self, block: &BlockEnv) -> (CfgEnv<SpecId>, BlockEnv) {
        let mut cfg = self.block_cfg(block);
        if cfg.enable_amsterdam_eip8037 {
            // revm splits regular gas from the state gas reservoir using this cap.
            // The transaction already carries the RPC limit on total gas.
            cfg.tx_gas_limit_cap = Some(eip7825::TX_GAS_LIMIT_CAP);
        }
        let block = block_env_for_execution(&cfg, block);
        (cfg, block)
    }
}

/// Apertum's header difficulty is exposed to the EVM as PREVRANDAO by Subnet-EVM.
/// Keep the shared Ethereum conversion unchanged for every other chain.
pub(super) fn block_env_for_execution(
    cfg: &CfgEnv<MainnetSpecId>,
    block_env: &BlockEnv,
) -> BlockEnv {
    if cfg.chain_id != APERTUM_CHAIN_ID {
        return block_env.clone();
    }

    let mut block_env = block_env.clone();
    block_env.prevrandao = Some(block_env.difficulty.into());
    block_env
}

/// Applies EIP-2935's parent-hash write before executing a block's transactions.
///
/// Shared with the HyperEVM executor, whose execution rules match mainnet's.
pub(crate) fn apply_blockhashes_contract_call<StateDB>(
    cfg: &CfgEnv<MainnetSpecId>,
    parent_block_hash: H256,
    block_env: &BlockEnv,
    state: &mut StateDB,
) -> RpcResult<()>
where
    StateDB: DatabaseCommit + DatabaseRef + Debug,
    StateDB::Error: Sync + Send + 'static,
{
    if !cfg.spec.is_enabled_in(SpecId::PRAGUE) {
        return Ok(());
    }

    if block_env.number.is_zero() {
        return Ok(());
    }

    let result = {
        let mut evm = create_main_evm_from_state(
            block_env.clone(),
            cfg.clone(),
            &*state,
            NoOpInspector {},
        );

        evm.system_call(HISTORY_STORAGE_ADDRESS, parent_block_hash.0.into())
            .map_err(|e| {
                let code = match e {
                    EVMError::Database(_) => DebankErrorCode::DataBaseFailed,
                    _ => DebankErrorCode::InternalError,
                };
                rpc_error_with_code(
                    code as i32,
                    format!("EIP-2935 blockhashes contract call failed: {e}"),
                )
            })?
    };

    state.commit(result.state);
    Ok(())
}

impl<DB: Sync + Send + 'static> GasFeeHandler for MainnetApiImpl<DB> {
    type Tx = TxEnv;

    fn consensus_tx_gas_limit_cap(&self, _spec: SpecId, block: &BlockEnv) -> u64 {
        match self.block_cfg(block).spec {
            SpecId::AMSTERDAM => TX_MAX_TOTAL_GAS_LIMIT,
            SpecId::OSAKA => eip7825::TX_GAS_LIMIT_CAP,
            _ => u64::MAX,
        }
    }
}

impl<DB> EvmExecutor for MainnetApiImpl<DB>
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
        let cfg = self.block_cfg(block_env);
        let block_env = block_env_for_execution(&cfg, block_env);
        let amsterdam = cfg.enable_amsterdam_eip8037;
        let mut tx = create_mainnet_txn_env(&block_env, cfg, request, db, chain_id)?;
        if amsterdam {
            tx.gas_limit = tx.gas_limit.min(TX_MAX_TOTAL_GAS_LIMIT);
        }
        Ok(tx)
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
        if self.evm_cfg.zksync {
            let caller = tx.caller;
            let to = tx.kind.to().copied();
            let data = tx.data;
            let gas_limit = tx.gas_limit;
            return crate::api_impl::zksync_era::execute_era_call(
                state,
                caller,
                to,
                data.as_ref(),
                gas_limit,
            );
        }

        let (cfg, block_env) = self.execution_env(block_env);
        let mut evm = create_main_evm_from_state(block_env, cfg, state, NoOpInspector {});

        leafage_evm_chains::transact_main_read_only(&mut evm, tx)
    }

    /// Keeps one EVM for the whole run, so its frame stack, instruction table
    /// and precompile set are built once instead of per call. zkSync calls
    /// keep the per-call path.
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
        if self.evm_cfg.zksync {
            return f(&mut |tx| self.transact(block_env, state.clone(), tx));
        }
        let (cfg, block_env) = self.execution_env(block_env);
        let mut evm = create_main_evm_from_state(block_env, cfg, state, NoOpInspector {});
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
        let (cfg, block_env) = self.execution_env(block_env);
        apply_blockhashes_contract_call(&cfg, header.parent_hash(), &block_env, state)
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
        let (cfg, block_env) = self.execution_env(block_env);
        let mut evm = create_main_evm_from_state(block_env, cfg, state, &mut inspector);

        let res = evm
            .inspect_tx_commit(tx)
            .map(|res| (res.into(), inspector_collect(inspector)));

        res
    }
}

impl ToJsonRpcError for InvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self {
            InvalidTransaction::LackOfFundForMaxFee { .. } => rpc_error_with_code(
                DebankErrorCode::BalanceExhausted as i32,
                "Insufficient funds".to_string(),
            ),
            InvalidTransaction::CallerGasLimitMoreThanBlock => rpc_error_with_code(
                DebankErrorCode::InvalidParams as i32,
                "Caller gas limit more than block".to_string(),
            ),
            InvalidTransaction::CallGasCostMoreThanGasLimit { .. } => rpc_error_with_code(
                DebankErrorCode::GasExhausted as i32,
                "Invalid gas limit".to_string(),
            ),
            InvalidTransaction::GasFloorMoreThanGasLimit { .. } => {
                rpc_error_with_code(DebankErrorCode::GasExhausted as i32, self.to_string())
            }
            InvalidTransaction::NonceOverflowInTransaction
            | InvalidTransaction::NonceTooHigh { .. }
            | InvalidTransaction::NonceTooLow { .. } => rpc_error_with_code(
                DebankErrorCode::NonceError as i32,
                "Invalid nonce".to_string(),
            ),
            e => rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e.to_string()),
        }
    }
}

impl GetTransactionError for InvalidTransaction {
    fn get_transaction_error(&self) -> Option<InvalidTransaction> {
        Some(self.clone())
    }
}

impl TxSetter for TxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.gas_limit = gas_limit;
    }
}

#[cfg(test)]
mod apertum_tests {
    use super::*;

    #[test]
    fn uses_apertum_fork_schedule_for_historical_blocks() {
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
        cfg.chain_id = APERTUM_CHAIN_ID;
        let block_at = |timestamp| BlockEnv {
            timestamp: U256::from(timestamp),
            ..Default::default()
        };

        for (timestamp, spec) in [
            (1_709_740_799, MainnetSpecId::LONDON),
            (APERTUM_SHANGHAI_TIMESTAMP, MainnetSpecId::SHANGHAI),
            (APERTUM_CANCUN_TIMESTAMP, MainnetSpecId::CANCUN),
        ] {
            let actual = cfg_for_block(&cfg, &block_at(timestamp), None);
            let expected = CfgEnv::new_with_spec(spec);
            assert_eq!(actual.spec, expected.spec);
            assert_eq!(actual.gas_params, expected.gas_params);
        }

        cfg.chain_id = 1;
        let unchanged = cfg_for_block(&cfg, &block_at(0u64), None);
        assert_eq!(unchanged.spec, MainnetSpecId::OSAKA);
        assert_eq!(unchanged.gas_params, cfg.gas_params);
    }

    #[test]
    fn apertum_execution_uses_header_difficulty_as_prevrandao_only_for_apertum() {
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = APERTUM_CHAIN_ID;
        let mut env = BlockEnv {
            difficulty: U256::from(1),
            ..Default::default()
        };
        env.prevrandao = None;

        assert_eq!(
            block_env_for_execution(&cfg, &env).prevrandao,
            Some(env.difficulty.into())
        );

        cfg.chain_id = 1;
        assert_eq!(block_env_for_execution(&cfg, &env).prevrandao, None);
    }
}

impl GetHaltReason for HaltReason {
    fn get_halt_reason(&self) -> Option<HaltReason> {
        Some(self.clone())
    }
}

impl<DB> ApiCore for MainnetApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
impl MainnetApiImpl<()> {
    pub(crate) fn for_test(spec: SpecId, forks: Option<EthSpec>) -> Self {
        Self::new(
            (),
            CfgEnv::new_with_spec(spec),
            forks,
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::core::call_executor_test::assert_matches_transact;

    #[test]
    fn mainnet_follows_height_and_time_unless_pinned() {
        use crate::api_impl::mainnet::ethereum_forks;
        use alloy_hardforks::ethereum::mainnet::{MAINNET_LONDON_BLOCK, MAINNET_OSAKA_TIMESTAMP};

        let scheduled = MainnetApiImpl::for_test(SpecId::AMSTERDAM, ethereum_forks(1, false));
        let mut block = BlockEnv {
            number: U256::from(MAINNET_LONDON_BLOCK - 1),
            timestamp: U256::ZERO,
            ..Default::default()
        };
        let cfg = scheduled.block_cfg(&block);
        assert_eq!(cfg.spec, SpecId::BERLIN);
        assert!(!cfg.enable_amsterdam_eip2780 && !cfg.enable_amsterdam_eip8037);
        block.number = U256::from(MAINNET_LONDON_BLOCK);
        assert_eq!(scheduled.block_cfg(&block).spec, SpecId::LONDON);
        block.timestamp = U256::from(MAINNET_OSAKA_TIMESTAMP - 1);
        assert_eq!(scheduled.block_cfg(&block).spec, SpecId::PRAGUE);
        block.timestamp = U256::from(MAINNET_OSAKA_TIMESTAMP);
        assert_eq!(scheduled.block_cfg(&block).spec, SpecId::OSAKA);
        let pinned = MainnetApiImpl::for_test(SpecId::AMSTERDAM, ethereum_forks(1, true));
        assert_eq!(pinned.block_cfg(&block).spec, SpecId::AMSTERDAM);
        block.timestamp = U256::from(alloy_hardforks::sepolia::SEPOLIA_AMSTERDAM_TIMESTAMP);
        let sepolia = MainnetApiImpl::for_test(SpecId::OSAKA, ethereum_forks(11_155_111, false));
        assert_eq!(sepolia.block_cfg(&block).spec, SpecId::AMSTERDAM);
        assert_eq!(scheduled.block_cfg(&block).spec, SpecId::OSAKA);
    }

    /// A multicall's calls run on one EVM give the same results as a fresh
    /// EVM per call.
    #[test]
    fn call_executor_matches_per_call_transact() {
        let api = MainnetApiImpl::for_test(SpecId::OSAKA, None);
        let block_env = BlockEnv {
            basefee: 3,
            beneficiary: alloy::primitives::Address::repeat_byte(0xbb),
            ..Default::default()
        };
        assert_matches_transact(&api, &block_env, |tx| tx);
    }
}

#[cfg(test)]
mod apertum_precompile_tests {
    use super::*;
    use alloy::rpc::types::{TransactionInput, TransactionRequest};
    use leafage_evm_types::{Address, Bytes};
    use revm::database::{CacheDB, EmptyDB};

    #[test]
    fn apertum_p256_follows_granite_in_calls_and_traces() {
        // Valid RIP-7212 vector; official Apertum eth_call returns 1 after Granite.
        let valid: Bytes = "4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e".parse().unwrap();
        for inspect in [false, true] {
            for input in [valid.clone(), Bytes::from(vec![0u8; 160])] {
                let mut gas = Vec::new();
                for (chain_id, timestamp, active) in [
                    (2786, 1_763_567_999, false),
                    (2786, 1_763_568_000, true),
                    (2786, 1_790_089_200, true),
                    (1, 1_763_568_000, false),
                ] {
                    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
                    cfg.chain_id = chain_id;
                    cfg.disable_balance_check = true;
                    cfg.disable_base_fee = true;
                    let api: MainnetApiImpl<()> = ApiImpl::new(
                        (),
                        cfg,
                        None,
                        None,
                        None,
                        None,
                        false,
                        false,
                        String::new(),
                        0,
                        None,
                        None,
                        None,
                    );
                    let block = BlockEnv {
                        timestamp: U256::from(timestamp),
                        ..Default::default()
                    };
                    let mut db = CacheDB::new(EmptyDB::default());
                    let request = CallRequest {
                        inner: TransactionRequest::default()
                            .to(Address::from_word(U256::from(256).into()))
                            .from(Address::repeat_byte(0x11))
                            .gas_limit(100_000)
                            .input(TransactionInput::new(input.clone())),
                        other: Default::default(),
                    };
                    let tx = api
                        .create_txn_env(&BlockInfo::default(), &block, request, &db, chain_id)
                        .unwrap();
                    let result = if inspect {
                        api.inspect_tx_commit(
                            &block,
                            &mut db,
                            TracingInspectorConfig::default_parity(),
                            |_| (),
                            tx,
                        )
                        .unwrap()
                        .0
                    } else {
                        api.transact(&block, &db, tx).unwrap()
                    };
                    assert!(result.is_success(), "{result:?}");
                    let expected: Bytes = if active && input == valid {
                        U256::from(1).to_be_bytes::<32>().to_vec().into()
                    } else {
                        Bytes::new()
                    };
                    assert_eq!(
                        result.output().unwrap(),
                        &expected,
                        "chain {chain_id}, timestamp {timestamp}, inspect {inspect}"
                    );
                    gas.push(result.tx_gas_used());
                }
                assert_eq!(gas[1] - gas[0], 6900);
                assert_eq!(gas[2], gas[1]);
                assert_eq!(gas[3], gas[0]);
            }
        }
    }
}

#[cfg(test)]
mod apertum_execution_tests {
    use super::*;
    use leafage_evm_types::{Address, Bytes};
    use revm::{bytecode::Bytecode, database::InMemoryDB, state::AccountInfo};

    fn api(chain_id: u64) -> MainnetApiImpl<()> {
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = chain_id;
        ApiImpl::new(
            (),
            cfg,
            None,
            None,
            None,
            None,
            false,
            false,
            String::new(),
            0,
            None,
            None,
            None,
        )
    }

    fn block() -> BlockEnv {
        BlockEnv {
            timestamp: U256::from(1_763_568_000u64),
            gas_limit: 12_000_000,
            ..Default::default()
        }
    }

    fn tx(target: Address) -> TxEnv {
        TxEnv::builder()
            .caller(Address::repeat_byte(0x11))
            .to(target)
            .gas_limit(100_000)
            .gas_price(1)
            .chain_id(None)
            .build()
            .unwrap()
    }

    fn state() -> InMemoryDB {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            Address::repeat_byte(0x11),
            AccountInfo {
                balance: U256::from(1_000_000),
                ..Default::default()
            },
        );
        db
    }

    #[test]
    fn apertum_stateful_precompiles_request_fallback_in_calls_and_traces() {
        for suffix in [1, 3, 4, 5] {
            let mut bytes = [0u8; 20];
            bytes[0] = 2;
            bytes[19] = suffix;
            let target = Address::from(bytes);
            // Test both direct calls and all four EVM call opcodes. A nested
            // failure must abort the RPC, even if the contract ignores success.
            for opcode in [None, Some(0xf1), Some(0xf2), Some(0xf4), Some(0xfa)] {
                for inspect in [false, true] {
                    for chain_id in [2786, 1] {
                        let mut db = state();
                        let to = if let Some(opcode) = opcode {
                            let wrapper = Address::repeat_byte(0x22);
                            let mut code = vec![0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0];
                            if opcode == 0xf1 || opcode == 0xf2 {
                                code.extend([0x60, 0]);
                            }
                            code.push(0x73);
                            code.extend(target.as_slice());
                            code.extend([0x61, 0xff, 0xff, opcode, 0x50, 0]);
                            db.insert_account_info(
                                wrapper,
                                AccountInfo::from_bytecode(Bytecode::new_raw(code.into())),
                            );
                            wrapper
                        } else {
                            target
                        };
                        let api = api(chain_id);
                        let result = if inspect {
                            api.inspect_tx_commit(
                                &block(),
                                &mut db,
                                TracingInspectorConfig::default_parity(),
                                |_| (),
                                tx(to),
                            )
                            .map(|(result, _)| result)
                        } else {
                            api.transact(&block(), &db, tx(to))
                        };
                        if chain_id == 2786 {
                            let error = result.unwrap_err();
                            assert_eq!(
                                error.to_rpc_error().code(),
                                -39008,
                                "{target}, opcode={opcode:?}, inspect={inspect}: {error:?}"
                            );
                            assert!(error.to_string().contains(&target.to_string()));
                        } else {
                            assert!(result.unwrap().is_success());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn apertum_fallback_does_not_leak_state_into_next_call() {
        let api = api(2786);
        let db = state();
        let target: Address = "0200000000000000000000000000000000000005".parse().unwrap();
        api.with_call_executor(&block(), &db, |execute| {
            for _ in 0..2 {
                assert_eq!(
                    execute(tx(target)).unwrap_err().to_rpc_error().code(),
                    -39008
                );
                assert!(execute(tx(Address::repeat_byte(0x33)))
                    .unwrap()
                    .is_success());
            }
        });
    }

    #[test]
    fn apertum_disables_storage_refunds_but_returns_unused_gas() {
        let target = Address::repeat_byte(0x22);
        // Clear a nonzero slot; reset an initially zero slot; revert a clear.
        for (code, original, expected_refund, success) in [
            (vec![0x60, 0, 0x60, 0, 0x55, 0], 1, 4_800, true),
            (
                vec![0x60, 1, 0x60, 0, 0x55, 0x60, 0, 0x60, 0, 0x55, 0],
                0,
                19_900,
                true,
            ),
            (
                vec![0x60, 0, 0x60, 0, 0x55, 0x60, 0, 0x60, 0, 0xfd],
                1,
                0,
                false,
            ),
        ] {
            for inspect in [false, true] {
                let mut results = Vec::new();
                for chain_id in [2786, 1] {
                    let mut db = state();
                    db.insert_account_info(
                        target,
                        AccountInfo::from_bytecode(Bytecode::new_raw(Bytes::from(code.clone()))),
                    );
                    db.insert_account_storage(target, U256::ZERO, U256::from(original))
                        .unwrap();
                    let api = api(chain_id);
                    let result = if inspect {
                        api.inspect_tx_commit(
                            &block(),
                            &mut db,
                            TracingInspectorConfig::default_parity(),
                            |_| (),
                            tx(target),
                        )
                        .unwrap()
                        .0
                    } else {
                        api.transact(&block(), &db, tx(target)).unwrap()
                    };
                    assert_eq!(result.is_success(), success);
                    let expected = if chain_id == 2786 {
                        0
                    } else {
                        expected_refund.min(result.gas().total_gas_spent() / 5)
                    };
                    assert_eq!(
                        result.gas().inner_refunded(),
                        expected,
                        "chain={chain_id}, inspect={inspect}, code={code:?}"
                    );
                    assert!(result.tx_gas_used() < 100_000);
                    if inspect {
                        // With gas_price=1 the sender pays only gas actually used,
                        // not the entire gas limit. The RPC state is ephemeral.
                        assert_eq!(
                            db.cache.accounts[&Address::repeat_byte(0x11)].info.balance,
                            U256::from(1_000_000 - result.tx_gas_used())
                        );
                    }
                    results.push(result);
                }
                assert_eq!(
                    results[0].gas().total_gas_spent(),
                    results[1].gas().total_gas_spent()
                );
            }
        }
    }
}
