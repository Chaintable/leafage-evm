use super::trace::{record_subcall_trace_completion, ArcSubcallTraceSidecar};
use crate::api_impl::core::{ApiCore, CallExecutor, EvmExecutor, GasFeeHandler};
use crate::api_impl::mainnet::evm::create_mainnet_txn_env;
use crate::api_impl::ApiImpl;
use alloy_evm::EvmEnv;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::arc::{ArcChainConfig, ArcEvmFactory};
use leafage_evm_types::{BlockEnv, BlockInfo, CallRequest, MainnetSpecId};
use revm::{
    context::result::{EVMError, ExecutionResult, HaltReason, InvalidTransaction},
    context::TxEnv,
    database::WrapDatabaseRef,
    inspector::NoOpInspector,
    DatabaseCommit, DatabaseRef, InspectCommitEvm,
};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::fmt::Debug;

type ArcApiImpl<DB> = ApiImpl<DB, MainnetSpecId, ArcChainConfig>;

impl<DB> ArcApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    fn rpc_env(&self, block_env: &BlockEnv) -> EvmEnv<MainnetSpecId> {
        let mut cfg = self.evm_cfg.cfg.clone();
        // Arc RPC calls spend native USDC from the same balance used for gas.
        cfg.disable_fee_charge = true;
        EvmEnv::new(cfg, block_env.clone())
    }

    fn arc_factory(&self) -> Result<ArcEvmFactory, String> {
        self.evm_cfg
            .custom_cfg
            .map(ArcEvmFactory::new)
            .ok_or_else(|| "Arc EVM chain configuration is missing".to_string())
    }
}

impl<DB> GasFeeHandler for ArcApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Tx = TxEnv;
}

impl<DB> EvmExecutor for ArcApiImpl<DB>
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
        create_mainnet_txn_env(block_env, self.evm_cfg.cfg.clone(), request, db, chain_id)
    }

    fn transact<StateDB>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        let factory = self.arc_factory().map_err(EVMError::Custom)?;
        let env = self.rpc_env(block_env);
        let mut evm = factory
            .create(env, WrapDatabaseRef(state), NoOpInspector {})
            .map_err(|err| EVMError::Custom(err.to_string()))?;
        evm.transact_read_only(tx)
    }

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
        let factory = match self.arc_factory() {
            Ok(factory) => factory,
            Err(err) => return f(&mut |_tx| Err(EVMError::Custom(err.clone()))),
        };
        let env = self.rpc_env(block_env);
        let mut evm = match factory.create(env, WrapDatabaseRef(state), NoOpInspector {}) {
            Ok(evm) => evm,
            Err(err) => {
                let msg = err.to_string();
                return f(&mut |_tx| Err(EVMError::Custom(msg.clone())));
            }
        };
        f(&mut |tx| evm.transact_read_only(tx))
    }

    fn transact_for_estimation<StateDB>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        let factory = self.arc_factory().map_err(EVMError::Custom)?;
        let mut cfg = self.evm_cfg.cfg.clone();
        // Match Writer estimation: reserving gas must not reduce the USDC
        // balance used by the business call. Keep GASPRICE and BASEFEE intact.
        cfg.disable_fee_charge = true;
        let env = EvmEnv::new(cfg, block_env.clone());
        let mut evm = factory
            .create(env, WrapDatabaseRef(state), NoOpInspector {})
            .map_err(|err| EVMError::Custom(err.to_string()))?;
        // Discard all state, including refunds: no probe may fund the next one.
        evm.transact_read_only(tx)
    }

    fn inspect_tx_commit<StateDB, R, F>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Self::Tx,
    ) -> Result<
        (ExecutionResult<Self::EvmHaltReason>, R),
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseCommit + DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
        F: FnOnce(TracingInspector) -> R,
    {
        let factory = self.arc_factory().map_err(EVMError::Custom)?;
        let env = self.rpc_env(block_env);
        let mut inspectors = (
            TracingInspector::new(inspector_cfg),
            ArcSubcallTraceSidecar::new(),
        );
        let mut evm = factory
            .create(env, WrapDatabaseRef(state), &mut inspectors)
            .map_err(|err| EVMError::Custom(err.to_string()))?;
        evm.set_subcall_trace_completion_hook(record_subcall_trace_completion);
        let result = evm.inspect_tx_commit(tx)?;
        drop(evm);
        let (mut inspector, sidecar) = inspectors;
        sidecar.apply(&mut inspector).map_err(EVMError::Custom)?;
        Ok((result, inspector_collect(inspector)))
    }
}

impl<DB> ApiCore for ArcApiImpl<DB> where DB: Sync + Send + 'static {}
