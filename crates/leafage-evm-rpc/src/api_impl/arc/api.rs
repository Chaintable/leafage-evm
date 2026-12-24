use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::{
    ApiCore, Evm, EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use crate::error::rpc_error_with_code;
use alloy::consensus::transaction::Recovered;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::evm::DynDatabase;
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerResult, TxRegistry};
use evm2::{EvmFeatures, SpecId, TxResult, Version};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::arc::ArcChainConfig;
use leafage_evm_chains::arc::{
    arc_execution_config, arc_tx_registry, new_arc_evm, ArcEvmEnvError, ArcEvmTypes, ArcInspector,
    ArcInvalidTransaction, ArcPrecompiles,
};
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode};

type ArcApiImpl<DB> = ApiImpl<DB, SpecId, ArcChainConfig>;

impl<DB> GasFeeHandler for ArcApiImpl<DB> where DB: Sync + Send + 'static {}

impl<DB> EvmExecutor for ArcApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Types = ArcEvmTypes;
    type TransactionError = ArcInvalidTransaction;

    // Cannot fail; `create_txn_env` rejects environments Arc does not support.
    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        let cfg = &self.evm_cfg.cfg;
        let mut version = Version::new(cfg.spec);
        cfg.apply(&mut version);
        // Arc RPC calls spend native USDC from the same balance used for gas. As on the Writer,
        // reserving gas must not reduce the balance the business call uses, also in estimates.
        // GASPRICE and BASEFEE stay intact.
        version.features.remove(
            EvmFeatures::FEE_CHARGE | EvmFeatures::BALANCE_CHECK | EvmFeatures::BALANCE_TOP_UP,
        );
        let hardfork_flags = self
            .evm_cfg
            .custom_cfg
            .unwrap_or_default()
            .hardforks()
            .flags_at(
                block_env.number.saturating_to(),
                block_env.timestamp.saturating_to(),
            );
        (
            hardfork_flags,
            arc_execution_config(hardfork_flags, version),
        )
    }

    fn tx_registry(&self, _spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        arc_tx_registry()
    }

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        Box::new(ArcPrecompiles::new(spec))
    }

    fn new_evm(&self, block_env: BlockEnvExt, db: impl DynDatabase + 'static) -> Evm<Self> {
        let (hardfork_flags, config) = self.evm_config(&block_env);
        new_arc_evm(
            hardfork_flags,
            config,
            block_env,
            self.tx_registry(hardfork_flags),
            db,
            self.precompiles(hardfork_flags),
        )
    }

    fn create_txn_env(
        &self,
        _block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        let cfg = &self.evm_cfg.cfg;
        let evm_failed = |message| rpc_error_with_code(DebankErrorCode::EvmFailed as i32, message);
        let Some(chain_config) = &self.evm_cfg.custom_cfg else {
            return Err(evm_failed(
                "Arc EVM chain configuration is missing".to_string(),
            ));
        };
        ArcEvmEnvError::check(chain_config, cfg.chain_id, cfg.spec, evm.block())
            .map_err(|err| evm_failed(err.to_string()))?;
        create_mainnet_txn_env(cfg, request, evm, cfg.chain_id)
    }

    fn inspect_tx_commit<R, F>(
        &self,
        evm: &mut Evm<Self>,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<(TxResult<Self::Types>, R)>
    where
        F: FnOnce(TracingInspector) -> R,
    {
        let mut inspector = ArcInspector::new(TracingInspector::new(inspector_cfg));
        let res = evm.transact_with_inspector(&tx, &mut inspector)?.commit();
        Ok((res, inspector_collect(inspector.into_inner())))
    }
}

impl ToJsonRpcError for ArcInvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        rpc_error_with_code(DebankErrorCode::EvmFailed as i32, self.to_string())
    }
}

impl<DB> ApiCore for ArcApiImpl<DB> where DB: Sync + Send + 'static {}
