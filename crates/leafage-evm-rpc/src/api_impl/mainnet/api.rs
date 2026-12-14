use crate::api_impl::core::{
    ApiCore, CallExecutor, EvmExecutor, GasFeeHandler, GetHaltReason, GetTransactionError,
    ToJsonRpcError, TxSetter,
};
use crate::api_impl::mainnet::evm::{create_main_evm_from_state, create_mainnet_txn_env};
use crate::api_impl::ApiImpl;
use crate::error::rpc_error_with_code;
use alloy::consensus::BlockHeader;
use alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS;
use alloy_hardforks::EthereumChainHardforks;
use jsonrpsee::core::RpcResult;
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode, MainnetSpecId, H256};
use revm::context::result::{EVMError, HaltReason, InvalidTransaction};
use revm::context::{result::ExecutionResult, BlockEnv, CfgEnv, TxEnv};
use revm::inspector::NoOpInspector;
use revm::primitives::{eip7825, hardfork::SpecId};
use revm::ExecuteEvm;
use revm::InspectCommitEvm;
use revm::SystemCallEvm;
use revm::{DatabaseCommit, DatabaseRef};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::fmt::Debug;

pub(crate) type MainnetApiImpl<DB> = ApiImpl<DB, MainnetSpecId, EthereumChainHardforks>;

// EIP-8037 caps total gas separately from the EIP-7825 execution budget.
const TX_MAX_TOTAL_GAS_LIMIT: u64 = u32::MAX as u64;

impl<DB> MainnetApiImpl<DB> {
    fn block_spec(&self, block: &BlockEnv) -> SpecId {
        match &self.evm_cfg.custom_cfg {
            Some(forks) => alloy_evm::spec_by_timestamp_and_block_number(
                forks,
                block.timestamp.saturating_to(),
                block.number.saturating_to(),
            ),
            None => self.evm_cfg.cfg.spec,
        }
    }

    fn block_cfg(&self, block: &BlockEnv) -> CfgEnv<SpecId> {
        let mut cfg = self.evm_cfg.cfg.clone();
        let spec = self.block_spec(block);
        if spec != cfg.spec {
            cfg.set_spec_and_mainnet_gas_params(spec);
            // revm's setter enables these flags on upgrade but leaves them set on downgrade.
            cfg.enable_amsterdam_eip2780 = spec.is_enabled_in(SpecId::AMSTERDAM);
            cfg.enable_amsterdam_eip8037 = cfg.enable_amsterdam_eip2780;
        }
        if cfg.enable_amsterdam_eip8037 {
            // revm uses this cap to split regular gas from the state gas reservoir.
            // The RPC cap has already been applied to the transaction's total gas.
            cfg.tx_gas_limit_cap = Some(eip7825::TX_GAS_LIMIT_CAP);
        }
        cfg
    }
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
        match self.block_spec(block) {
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
        let mut tx =
            create_mainnet_txn_env(block_env, self.evm_cfg.cfg.clone(), request, db, chain_id)?;
        if self.block_spec(block_env).is_enabled_in(SpecId::AMSTERDAM) {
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

        let mut evm = create_main_evm_from_state(
            block_env.clone(),
            self.block_cfg(block_env),
            state,
            NoOpInspector {},
        );

        let res = evm.transact(tx).map(|res| res.result.into());
        res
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
        let mut evm = create_main_evm_from_state(
            block_env.clone(),
            self.block_cfg(block_env),
            state,
            NoOpInspector {},
        );
        f(&mut |tx| {
            // `transact` finalizes the journal on success and on error, so the
            // next call starts from the unchanged state.
            evm.transact(tx).map(|res| res.result)
        })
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
        apply_blockhashes_contract_call(
            &self.block_cfg(block_env),
            header.parent_hash(),
            block_env,
            state,
        )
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
        let mut evm = create_main_evm_from_state(
            block_env.clone(),
            self.block_cfg(block_env),
            state,
            &mut inspector,
        );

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

impl GetHaltReason for HaltReason {
    fn get_halt_reason(&self) -> Option<HaltReason> {
        Some(self.clone())
    }
}

impl<DB> ApiCore for MainnetApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
impl MainnetApiImpl<()> {
    pub(crate) fn for_test(spec: SpecId, forks: Option<EthereumChainHardforks>) -> Self {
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
        use alloy_hardforks::ethereum::mainnet::{MAINNET_LONDON_BLOCK, MAINNET_OSAKA_TIMESTAMP};
        use leafage_evm_types::U256;

        let scheduled =
            MainnetApiImpl::for_test(SpecId::AMSTERDAM, Some(EthereumChainHardforks::mainnet()));
        let mut block = BlockEnv {
            number: U256::from(MAINNET_LONDON_BLOCK - 1),
            timestamp: U256::ZERO,
            ..Default::default()
        };
        let cfg = scheduled.block_cfg(&block);
        assert_eq!(cfg.spec, SpecId::BERLIN);
        assert!(!cfg.enable_amsterdam_eip2780 && !cfg.enable_amsterdam_eip8037);
        block.number = U256::from(MAINNET_LONDON_BLOCK);
        assert_eq!(scheduled.block_spec(&block), SpecId::LONDON);
        block.timestamp = U256::from(MAINNET_OSAKA_TIMESTAMP - 1);
        assert_eq!(scheduled.block_spec(&block), SpecId::PRAGUE);
        block.timestamp = U256::from(MAINNET_OSAKA_TIMESTAMP);
        assert_eq!(scheduled.block_spec(&block), SpecId::OSAKA);
        assert_eq!(
            MainnetApiImpl::for_test(SpecId::AMSTERDAM, None).block_spec(&block),
            SpecId::AMSTERDAM
        );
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
