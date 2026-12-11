use super::mainnet::api::InvalidTransaction;
use super::types::{ExecutionResult, HaltReason};
pub(crate) use crate::api_impl::core::ApiBase;
use alloy::consensus::transaction::Recovered;
use alloy::consensus::BlockHeader;
use alloy::eips::eip2718::Typed2718;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::evm::DynDatabase;
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerError, TxRegistry};
use evm2::{EvmTypes, EvmTypesHost, TxResult};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{Evm2State, EvmStorageRead};
use leafage_evm_types::{BlockId, BlockInfo, CallRequest, H256};
use revm::primitives::eip7825;
use std::fmt::Debug;
use std::sync::Arc;

pub(crate) type Evm<C> = evm2::Evm<'static, <C as EvmExecutor>::Types>;
pub(crate) type Tx<C> = <<C as EvmExecutor>::Types as EvmTypesHost>::Tx;
pub(crate) type Spec<C> = <<C as EvmExecutor>::Types as EvmTypesHost>::SpecId;

pub(crate) trait ApiCore: ApiBase + EvmExecutor + GasFeeHandler {}

pub(crate) trait GasFeeHandler: EvmExecutor {
    /// Resolve the chain's per-transaction gas cap at the requested execution
    /// block. Chains whose forks map to the same Ethereum spec can select their
    /// own schedule from `block_env`.
    fn consensus_tx_gas_limit_cap(&self, spec: Spec<Self>, _block_env: &BlockEnvExt) -> u64 {
        if spec.into() >= evm2::SpecId::OSAKA {
            eip7825::TX_GAS_LIMIT_CAP
        } else {
            u64::MAX
        }
    }

    fn virtual_balance(&self) -> Option<alloy::primitives::U256> {
        None
    }

    fn gas_allowance(
        &self,
        _request: &CallRequest,
        tx: &Recovered<Tx<Self>>,
        evm: &mut Evm<Self>,
    ) -> RpcResult<u64> {
        use crate::error::rpc_error_with_code;
        use alloy::consensus::Transaction as _;
        use leafage_evm_types::DebankErrorCode;

        let caller = evm.read_account_info(&tx.signer()).map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        let balance = caller
            .map(|acc| acc.balance)
            .unwrap_or_default()
            .checked_sub(tx.value())
            .ok_or_else(|| {
                rpc_error_with_code(
                    DebankErrorCode::BalanceExhausted as i32,
                    "Insufficient funds".to_string(),
                )
            })?;
        Ok(balance
            .checked_div(alloy::primitives::U256::from(tx.max_fee_per_gas()))
            .unwrap_or_default()
            .saturating_to::<u64>())
    }

    fn estimate_l1_overhead(
        &self,
        _block: &BlockInfo,
        _tx: Recovered<Tx<Self>>,
        _evm: &mut Evm<Self>,
    ) -> u64 {
        0
    }
}

pub(crate) trait EvmExecutor: Sync + Send + 'static {
    type Types: EvmTypes<
        Tx: TxSetter + Typed2718 + alloy::consensus::Transaction + Clone,
        EvmExt: Default,
        BlockEnvExt: Default + Send + Sync,
    >;

    /// The spec of a block, and the execution config holding the feature
    /// flags and the instruction table.
    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>);

    /// The handlers of the transaction types the chain accepts.
    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>>;

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>>;

    /// One EVM serves every transaction of a request.
    fn new_evm(&self, block_env: BlockEnvExt, db: impl DynDatabase + 'static) -> Evm<Self> {
        let (spec, config) = self.evm_config(&block_env);
        evm2::Evm::new_with_execution_config(
            config,
            spec,
            block_env.with_ext(Default::default()),
            self.tx_registry(spec),
            db,
            self.precompiles(spec),
        )
    }

    fn create_txn_env(
        &self,
        block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>>;

    fn apply_pre_execution_changes(
        &self,
        _header: impl BlockHeader,
        _evm: &mut Evm<Self>,
    ) -> RpcResult<()> {
        Ok(())
    }

    /// Executes `tx` and discards its state changes; reads stay cached.
    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> Result<ExecutionResult, HandlerError> {
        evm.call_tx(&tx)?.try_into()
    }

    /// Execute an isolated gas-estimation probe. Chains may override execution
    /// settings without changing ordinary calls or committed simulations.
    fn transact_for_estimation(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> Result<ExecutionResult, HandlerError> {
        self.transact(evm, tx)
    }

    /// Runs `f` with an executor for a run of independent read-only calls that
    /// share `block_env` and `state`, such as the calls of one multicall. Each
    /// call behaves exactly like [`Self::transact`] and never sees another
    /// call's state changes. The executor is one EVM for the whole run. A call
    /// that panics may leave that EVM mid-transaction, so the executor must not
    /// be called again after a panic.
    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnvExt,
        state: &StateDB,
        f: impl FnOnce(&mut CallExecutor<Self>) -> R,
    ) -> R
    where
        StateDB: DynDatabase + Clone + 'static,
    {
        f(&mut self.new_evm(block_env.clone(), state.clone()))
    }

    fn inspect_tx_commit<R, F>(
        &self,
        evm: &mut Evm<Self>,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Recovered<Tx<Self>>,
    ) -> Result<(ExecutionResult, R), HandlerError>
    where
        F: FnOnce(TracingInspector) -> R,
    {
        let mut inspector = TracingInspector::new(inspector_cfg);
        let res = evm
            .transact_with_inspector(&tx, &mut inspector)?
            .commit()
            .try_into()?;
        Ok((res, inspector_collect(inspector)))
    }
}

/// The executor of a [`EvmExecutor::with_call_executor`] run.
pub(crate) type CallExecutor<E> = Evm<E>;

pub(crate) trait TxSetter {
    fn set_gas_limit(&mut self, gas_limit: u64);

    /// Assign chain-specific replay context to one entry in a stateful RPC batch.
    fn set_stateful_simulation_context(&mut self, _block_hash: H256, _index: u64) {}

    /// Mark this transaction as a gas-estimation run. Chains whose gas
    /// accounting depends on the run mode (Arbitrum's L1 poster padding)
    /// override this; the default is a no-op.
    fn set_gas_estimation(&mut self) {}
}

pub(crate) trait ToJsonRpcError: std::fmt::Display {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned;
}

pub(crate) trait GetTransactionError {
    fn get_transaction_error(&self) -> Option<InvalidTransaction<'_>>;
}

pub(crate) trait GetHaltReason {
    fn get_halt_reason(&self) -> Option<HaltReason>;
}

pub(crate) struct Api<C> {
    pub inner: Arc<C>,
}

impl<C> Clone for Api<C> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<C: ApiBase> Api<C> {
    /// Error for a block this node has no state for: `-39007 InvalidBlockID`
    /// on archive, `-39006 BlockNotFound` on a state node, where nodex-proxy
    /// retries the request against archive. leafage-py parses these
    /// messages, so the text must not change.
    pub(crate) fn block_unavailable_err(
        &self,
        block_id: impl Debug,
    ) -> jsonrpsee::types::ErrorObjectOwned {
        use crate::error::rpc_error_with_code;
        use leafage_evm_types::DebankErrorCode;

        if self.inner.evm_cfg().is_archive {
            rpc_error_with_code(
                DebankErrorCode::InvalidBlockID as i32,
                format!("block block_id {:?} is invalid", block_id),
            )
        } else {
            rpc_error_with_code(
                DebankErrorCode::BlockNotFound as i32,
                format!("block block_id {:?} not found for state node", block_id),
            )
        }
    }
}

impl<C: ApiBase> Api<C>
where
    C::DB: EvmStorageRead<Evm2State>,
{
    /// State at `block_id`, failing with [`block_lookup_err`] or
    /// [`Self::block_unavailable_err`].
    ///
    /// [`block_lookup_err`]: crate::error::block_lookup_err
    pub(crate) fn resolve_state(
        &self,
        block_id: BlockId,
    ) -> RpcResult<<C::DB as EvmStorageRead<Evm2State>>::StateDB> {
        self.inner
            .db()
            .state_at(block_id)
            .map_err(|e| crate::error::block_lookup_err(block_id, e))?
            .ok_or_else(|| self.block_unavailable_err(block_id))
    }
}
