use crate::api::PreApiServer;
use crate::api_impl::core::Api;
use crate::api_impl::engine::{ExecEngine, TraceOutput, TraceRequest};
use crate::api_impl::utils;
use crate::error::{block_lookup_err, database_rpc_err, internal_rpc_err};
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{BlockContext, EvmStorageRead};
use leafage_evm_types::{
    BlockId, BlockNumberOrTag, CallRequest, DefaultFrame, PreResult, TransactionInfo, H256,
};
use tokio_util::sync::CancellationToken;
use tracing::error;

impl<C> Api<C>
where
    C: ExecEngine,
    C::DB: EvmStorageRead,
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
        let mut sim = self.inner.open_simulation(state, &block, None)?;
        let (_, trace) = self
            .inner
            .simulate(&mut sim, request, None, TraceRequest::Geth)?;
        let TraceOutput::Geth(frame) = trace else {
            unreachable!("a Geth trace request returns a Geth frame");
        };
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
        let mut sim = self.inner.open_simulation(state, &block, None)?;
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
            let (exec_res, trace) =
                self.inner
                    .simulate(&mut sim, tx, tx_info.index, TraceRequest::Parity(tx_info))?;
            let TraceOutput::Parity(traces) = trace else {
                unreachable!("a Parity trace request returns Parity traces");
            };
            let mut pre_res = exec_res.into_pre();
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
    C: ExecEngine,
    C::DB: EvmStorageRead,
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
