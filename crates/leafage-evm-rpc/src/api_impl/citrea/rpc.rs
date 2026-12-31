//! Citrea-specific RPC methods.
use super::api::CitreaApiImpl;
use crate::{
    api_impl::{
        core::{Api, ApiBase, ToJsonRpcError},
        utils,
    },
    error::{database_rpc_err, internal_rpc_err},
};
use alloy::rpc::types::state::StateOverride;
use jsonrpsee::{core::RpcResult, proc_macros::rpc, RpcModule};
use leafage_evm_chains::citrea::l1_fee::diff_size_send_eth_eoa;
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead};
use leafage_evm_types::{block_env_from_block, BlockId, BlockNumberOrTag, CallRequest, U64};
use revm::database::CacheDB;
use serde::{Deserialize, Serialize};
use tracing::error;

/// Result of `eth_estimateDiffSize`, matching Citrea's wire format.
#[derive(Clone, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EstimatedDiffSize {
    /// Pure EVM gas estimate (excluding L1 fee overhead).
    pub gas: U64,
    /// Estimated compressed L1 state-diff byte size (including fixed overhead).
    pub l1_diff_size: U64,
}

#[rpc(server)]
trait CitreaRpc {
    #[method(name = "eth_estimateDiffSize")]
    async fn estimate_diff_size(
        &self,
        request: CallRequest,
        block_number: Option<BlockNumberOrTag>,
        state_overrides: Option<StateOverride>,
    ) -> RpcResult<EstimatedDiffSize>;
}

struct CitreaRpcImpl<DB>(Api<CitreaApiImpl<DB>>);

pub(crate) fn register<DB>(
    module: &mut RpcModule<()>,
    api: Api<CitreaApiImpl<DB>>,
) -> std::io::Result<()>
where
    DB: EvmStorageRead + BlockIndex + Send + Sync + 'static,
{
    module
        .merge(CitreaRpcServer::into_rpc(CitreaRpcImpl(api)))
        .map_err(std::io::Error::other)
}

#[async_trait::async_trait]
impl<DB> CitreaRpcServer for CitreaRpcImpl<DB>
where
    DB: EvmStorageRead + BlockIndex + Send + Sync + 'static,
{
    async fn estimate_diff_size(
        &self,
        request: CallRequest,
        block_number: Option<BlockNumberOrTag>,
        state_overrides: Option<StateOverride>,
    ) -> RpcResult<EstimatedDiffSize> {
        let api = self.0.clone();
        let limiter = api.inner.evm_cfg().exec_limiter.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |cancel| {
            let block_id = BlockId::Number(block_number.unwrap_or(BlockNumberOrTag::Latest));
            let state = api.resolve_state(block_id)?;
            let block = state
                .block_info_arc()
                .map_err(|e| database_rpc_err(e.to_string()))?;
            let block_env = block_env_from_block(&block);
            let cache_db = CacheDB::new(api.inner.wrap_storage(state));

            let est = api.estimate_evm_gas_with_state(
                request,
                block,
                block_env,
                cache_db,
                state_overrides,
                cancel,
            )?;

            let is_zero_value_transfer = est.no_code && est.tx.value.is_zero();
            let mut diff_size = api
                .inner
                .estimate_diff_size(&est.block_env, est.tx, &est.memory_db)
                .map_err(|e| e.to_rpc_error())?
                .ok_or_else(|| {
                    internal_rpc_err("diff size estimation failed for succeeding transaction")
                })?;

            // Match Citrea's MetaMask "send max" workaround for zero-value EOA transfers.
            if is_zero_value_transfer {
                diff_size = diff_size.saturating_add(diff_size_send_eth_eoa() as u64);
            }

            Ok(EstimatedDiffSize {
                gas: U64::from(est.gas),
                l1_diff_size: U64::from(diff_size),
            })
        })
        .await
        .inspect_err(|err| error!("Failed to spawn eth_estimateDiffSize: {:?}", err))
        .map_err(|_| internal_rpc_err("estimate diff size failed"))?
    }
}
