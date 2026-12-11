use crate::api::PreApiServer;
use crate::api_impl::evm2::core::{Api, ApiCore, ToJsonRpcError, TxSetter};
use crate::api_impl::evm2::types::ExecutionResult;
use crate::api_impl::evm2::utils::{self, block_env_from_block};
use crate::error::{block_lookup_err, database_rpc_err, internal_rpc_err};
use alloy::primitives::Bytes;
use alloy::rpc::types::trace::geth::GethDefaultTracingOptions;
use evm2::evm::{CacheDB, DbRef};
use evm2_inspectors::tracing::TracingInspectorConfig;
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{BlockContext, Evm2State, EvmStorageRead};
use leafage_evm_types::{
    BlockId, BlockNumberOrTag, CallRequest, DefaultFrame, PreResult, TransactionInfo, H256,
};
use tokio_util::sync::CancellationToken;
use tracing::error;

impl<C> Api<C>
where
    C: ApiCore,
    C::DB: EvmStorageRead<Evm2State>,
{
    async fn pre_trace_call_impl(
        &self,
        request: CallRequest,
        block_id: Option<BlockId>,
    ) -> RpcResult<DefaultFrame> {
        let limiter = self.inner.evm_cfg().exec_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.pre_trace_call_impl_inner(request, block_id)
        })
        .await
        .map_err(|_| internal_rpc_err("PreTraceCall failed".to_string()))?
    }

    fn pre_trace_call_impl_inner(
        &self,
        request: CallRequest,
        block_id: Option<BlockId>,
    ) -> RpcResult<DefaultFrame> {
        let resolved_id = block_id.unwrap_or(BlockId::Number(BlockNumberOrTag::Latest));
        let state = self
            .inner
            .db()
            .state_at(resolved_id)
            .map_err(|e| block_lookup_err(resolved_id, e))?
            .ok_or_else(|| self.block_unavailable_err(block_id))?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let block_env = block_env_from_block(&block);
        let mut evm = self.inner.new_evm(
            block_env,
            CacheDB::new(DbRef::new(self.inner.wrap_storage(state))),
        );

        // Use geth config to enable step recording for struct logs
        let trace_cfg = TracingInspectorConfig::default_geth();
        let tx = self.inner.create_txn_env(&block, request, &mut evm)?;

        let (exec_res, inspector) = self
            .inner
            .inspect_tx_commit(&mut evm, trace_cfg, |inspector| inspector, tx)
            .map_err(|e| e.to_rpc_error())?;

        // Extract gas_used and return_value from execution result
        let (gas_used, return_value) = match &exec_res {
            ExecutionResult::Success {
                gas, output, ..
            } => (gas.tx_gas_used(), output.data().clone()),
            ExecutionResult::Revert { gas, output, .. } => (gas.tx_gas_used(), output.clone()),
            ExecutionResult::Halt { gas, .. } => (gas.tx_gas_used(), Bytes::new()),
        };

        // Build geth traces with default options
        let geth_opts = GethDefaultTracingOptions::default();
        let mut frame = inspector.into_geth_builder().geth_traces(
            gas_used,
            !exec_res.is_success(),
            return_value,
            geth_opts,
        );
        // The revm path reports a zero refund where evm2-inspectors omits it.
        for log in &mut frame.struct_logs {
            log.refund_counter.get_or_insert(0);
        }

        Ok(frame)
    }

    async fn pre_trace_many_impl(
        &self,
        requests: Vec<CallRequest>,
        block_id: Option<BlockId>,
    ) -> RpcResult<Vec<PreResult>> {
        let limiter = self.inner.evm_cfg().exec_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |token| {
            this.pre_trace_many_impl_inner(requests, block_id, token)
        })
        .await
        .inspect_err(|err| error!("Failed to spawn pre_trace_many result: {:?}", err))
        .map_err(|_| internal_rpc_err("pre trace many failed"))?
    }

    fn pre_trace_many_impl_inner(
        &self,
        txs: Vec<CallRequest>,
        block_id: Option<BlockId>,
        cancellation_token: CancellationToken,
    ) -> RpcResult<Vec<PreResult>> {
        let resolved_id = block_id.unwrap_or(BlockId::Number(BlockNumberOrTag::Latest));
        let state = self
            .inner
            .db()
            .state_at(resolved_id)
            .map_err(|e| block_lookup_err(resolved_id, e))?
            .ok_or_else(|| self.block_unavailable_err(block_id))?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let block_env = block_env_from_block(&block);
        let mut evm = self.inner.new_evm(
            block_env,
            CacheDB::new(DbRef::new(self.inner.wrap_storage(state))),
        );
        let mut tx_index: u64 = 0;
        let mut log_index = 0;
        let mut pre_results: Vec<PreResult> = Vec::new();
        for tx in txs {
            if cancellation_token.is_cancelled() {
                return Err(internal_rpc_err(
                    "pre trace many cancelled by caller".to_string(),
                ));
            }
            let tx_info = TransactionInfo {
                hash: Some(H256::random()),
                index: Some(tx_index),
                block_hash: Some(block.header.hash),
                block_number: Some(block.header.number),
                block_timestamp: Some(block.header.timestamp),
                base_fee: block.header.base_fee_per_gas,
            };
            tx_index += 1;
            if let Some(last_res) = pre_results.last() {
                if last_res.error.code != 0 {
                    pre_results.push(last_res.clone());
                    continue;
                }
            }
            let trace_cfg = TracingInspectorConfig::default_parity();
            let mut tx = self.inner.create_txn_env(&block, tx, &mut evm)?;
            tx.inner_mut()
                .set_stateful_simulation_context(block.header.hash, tx_info.index.unwrap());
            let (exec_res, traces) = self
                .inner
                .inspect_tx_commit(
                    &mut evm,
                    trace_cfg,
                    |inspector| {
                        inspector
                            .into_parity_builder()
                            .into_localized_transaction_traces(tx_info)
                    },
                    tx,
                )
                .map_err(|e| e.to_rpc_error())?;
            let mut pre_res: PreResult = exec_res.into();
            for log in &mut pre_res.logs {
                log.log_index = Some(log_index);
                log.block_hash = Some(block.header.hash);
                log.block_number = Some(block.header.number);
                log.block_timestamp = Some(block.header.timestamp);
                log.transaction_hash = Some(tx_info.hash.unwrap());
                log.transaction_index = Some(tx_info.index.unwrap());
                log_index += 1;
            }
            pre_res.trace = traces;
            pre_results.push(pre_res);
        }
        Ok(pre_results)
    }
}

#[async_trait::async_trait]
impl<C> PreApiServer for Api<C>
where
    C: ApiCore,
    C::DB: EvmStorageRead<Evm2State>,
{
    async fn trace_many(
        &self,
        tx_hash: Vec<CallRequest>,
        block_id: Option<BlockId>,
    ) -> RpcResult<Vec<PreResult>> {
        self.pre_trace_many_impl(tx_hash, block_id).await
    }

    async fn trace_call(
        &self,
        request: CallRequest,
        block_id: Option<BlockId>,
    ) -> RpcResult<DefaultFrame> {
        self.pre_trace_call_impl(request, block_id).await
    }
}
