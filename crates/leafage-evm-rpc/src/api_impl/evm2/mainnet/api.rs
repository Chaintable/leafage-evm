use crate::api_impl::core::evm2_spec;
use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::{
    ApiCore, CallExecutor, Evm, EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx, TxSetter,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use crate::api_impl::mainnet::spec_at;
use crate::error::rpc_error_with_code;
use alloy::consensus::transaction::Recovered;
use alloy::consensus::{BlockHeader, Transaction as _};
use alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS;
use alloy_evm::eth::spec::EthSpec;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
use evm2::evm::{DynDatabase, SystemTx};
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerError, HandlerResult, TxRegistry};
use evm2::{BaseEvmTypes, EvmFeatures, EvmTypes, Precompiles, SpecId, TxResult, Version};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode, H256};
use std::convert::Infallible;

type MainnetApiImpl<DB> = ApiImpl<DB, SpecId, EthSpec>;

/// Applies EIP-2935's parent-hash write before executing a block's transactions.
///
/// Shared with the HyperEVM executor, whose execution rules match mainnet's.
pub(crate) fn apply_blockhashes_contract_call<T: EvmTypes>(
    parent_block_hash: H256,
    evm: &mut evm2::Evm<'_, T>,
) -> RpcResult<()> {
    if !evm.config_spec_id().into().enables(SpecId::PRAGUE) {
        return Ok(());
    }

    if evm.block().number.is_zero() {
        return Ok(());
    }

    // Dropping the executed call would discard its write.
    let _result = evm
        .system_call(SystemTx::new(
            HISTORY_STORAGE_ADDRESS,
            parent_block_hash.0.into(),
        ))
        .map_err(|e| {
            let code = match e {
                HandlerError::Database(_) => DebankErrorCode::DataBaseFailed,
                _ => DebankErrorCode::InternalError,
            };
            rpc_error_with_code(
                code as i32,
                format!("EIP-2935 blockhashes contract call failed: {e}"),
            )
        })?
        .commit();
    Ok(())
}

impl<DB: Sync + Send + 'static> GasFeeHandler for MainnetApiImpl<DB> {
    fn consensus_tx_gas_limit_cap(&self, spec: SpecId, _block_env: &BlockEnvExt) -> u64 {
        Version::base(spec).tx_gas_caps().0
    }
}

impl<DB> EvmExecutor for MainnetApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Types = BaseEvmTypes;
    type TransactionError = Infallible;

    fn evm_config(&self, block: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        let cfg = &self.evm_cfg.cfg;
        let spec = self.evm_cfg.custom_cfg.as_ref().map_or(cfg.spec, |forks| {
            evm2_spec(spec_at(forks, block.timestamp, block.number))
        });
        let mut version = Version::new(spec);
        cfg.apply(&mut version);
        if version.feature(EvmFeatures::EIP8037) {
            // The RPC cap limits total gas. Keep the fork's execution budget.
            version.tx_gas_limit_cap = Version::base(spec).tx_gas_limit_cap;
        }
        (spec, ExecutionConfig::for_spec_and_version(spec, version))
    }

    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        ethereum_tx_registry(spec)
    }

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        Box::new(Precompiles::base(spec))
    }

    fn create_txn_env(
        &self,
        _block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        let cfg = &self.evm_cfg.cfg;
        let mut tx = create_mainnet_txn_env(cfg, request, evm, cfg.chain_id)?;
        if evm.version().feature(EvmFeatures::EIP8037) {
            let limit = tx.gas_limit().min(evm.version().tx_total_gas_cap);
            tx.inner_mut().set_gas_limit(limit);
        }
        Ok(tx)
    }

    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        if self.evm_cfg.zksync {
            let caller = tx.signer();
            let to = tx.to();
            let data = tx.input().clone();
            let gas_limit = tx.gas_limit();
            return crate::api_impl::evm2::zksync_era::execute_era_call::<Self::Types, _>(
                evm.overlay_db_mut(),
                caller,
                to,
                data.as_ref(),
                gas_limit,
            );
        }

        evm.call_tx(&tx)
    }

    /// Keeps one EVM for the whole run, so its frame stack, instruction table
    /// and precompile set are built once instead of per call. zkSync calls
    /// take their branch in [`Self::transact`].
    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnvExt,
        state: StateDB,
        f: impl FnOnce(&mut CallExecutor<Self>) -> R,
    ) -> R
    where
        StateDB: DynDatabase + 'static,
    {
        f(&mut self.new_evm(*block_env, state))
    }

    fn apply_pre_execution_changes(
        &self,
        header: impl BlockHeader,
        evm: &mut Evm<Self>,
    ) -> RpcResult<()> {
        apply_blockhashes_contract_call(header.parent_hash(), evm)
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
        let mut inspector = TracingInspector::new(inspector_cfg);
        let res = evm.transact_with_inspector(&tx, &mut inspector)?.commit();
        Ok((res, inspector_collect(inspector)))
    }
}

// evm2 reports Ethereum's invalid transactions as HandlerError variants.
impl ToJsonRpcError for Infallible {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match *self {}
    }
}

impl TxSetter for TxEnvelope {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        match self {
            TxEnvelope::Legacy(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip2930(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip1559(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip4844(tx) => {
                AsMut::<alloy::consensus::TxEip4844>::as_mut(tx).gas_limit = gas_limit
            }
            TxEnvelope::Eip7702(tx) => tx.gas_limit = gas_limit,
        }
    }
}

impl<DB> ApiCore for MainnetApiImpl<DB> where DB: Sync + Send + 'static {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::evm2::core::{call_executor_test::assert_matches_transact, ChainCfg};
    use alloy::primitives::{Address, U256};

    /// A multicall's calls run on one EVM give the same results as a fresh
    /// EVM per call.
    #[test]
    fn call_executor_matches_per_call_transact() {
        let api = MainnetApiImpl::new(
            (),
            ChainCfg {
                spec: SpecId::OSAKA,
                chain_id: 1,
                tx_gas_limit_cap: None,
                enabled_features: EvmFeatures::empty(),
                disabled_features: EvmFeatures::empty(),
                max_code_size: None,
                max_initcode_size: None,
                max_blobs_per_tx: None,
            },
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
        );
        let block_env = BlockEnvExt {
            basefee: U256::from(3),
            beneficiary: Address::repeat_byte(0xbb),
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        };
        assert_matches_transact(&api, &block_env, |tx| tx);
    }
}
