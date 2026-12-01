//! Tempo-specific DeBank responses for sponsored estimates and account registration.
use super::{api::TempoApiImpl, events};
use crate::{
    api::{DebankApiClient, DebankApiServer},
    api_impl::{
        core::{Api, ApiBase, EvmExecutor, ToJsonRpcError},
        debank::combine_error_message,
        historical_overload::{historical_rpc_overloaded_error, is_historical_rpc_overloaded},
        utils,
    },
    error::{database_rpc_err, internal_rpc_err, rpc_error_with_code},
};
use alloy::primitives::Signature;
use jsonrpsee::{
    core::{ClientError, RpcResult},
    types::ErrorObjectOwned,
};
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead};
use leafage_evm_types::{
    block_env_from_block, BlockId, BlockOverrides, BlockType, CallRequest, DebankBlockContext,
    DebankSimulateResp, DebankSimulateStats, DebankSingleSimulateResult, H256, U256,
};
use revm::{bytecode::OpCode, database::CacheDB};
use revm_inspectors::tracing::{OpcodeFilter, TracingInspectorConfig};
use tokio_util::sync::CancellationToken;

const SPONSOR_GAS: u64 = 2_600;

fn historical_error(local: ErrorObjectOwned, remote: ClientError) -> ErrorObjectOwned {
    if is_historical_rpc_overloaded(&remote) {
        historical_rpc_overloaded_error()
    } else {
        rpc_error_with_code(
            local.code(),
            combine_error_message(local.message(), &remote),
        )
    }
}

impl<D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static> Api<TempoApiImpl<D>> {
    pub(super) async fn tempo_estimate(
        &self,
        request: CallRequest,
        ctx: Option<DebankBlockContext>,
        overrides: Option<BlockOverrides>,
    ) -> RpcResult<U256> {
        let marker = Signature::new(U256::ZERO, U256::ZERO, false);
        let sponsor = request
            .other
            .get_deserialized::<Signature>("feePayerSignature")
            .and_then(Result::ok);

        if sponsor != Some(marker)
            || (self.inner.forward_estimategas && self.inner.upstream_client.is_some())
        {
            return DebankApiServer::estimate_gas(&self.execution(), request, ctx, overrides).await;
        }

        let result = self
            .estimate_unspecified_sponsor(request.clone(), ctx.clone(), overrides.clone())
            .await;
        match result {
            Ok(gas) => Ok(gas),
            Err(err) => match self.should_try_historical(&ctx) {
                Some(client) => client
                    .estimate_gas(request, ctx, overrides)
                    .await
                    .map_err(|remote| historical_error(err, remote)),
                None => Err(err),
            },
        }
    }

    async fn estimate_unspecified_sponsor(
        &self,
        mut request: CallRequest,
        ctx: Option<DebankBlockContext>,
        overrides: Option<BlockOverrides>,
    ) -> RpcResult<U256> {
        // Bind fork selection and the common estimator to the same block, including for latest.
        let mut core = self.execution_core();
        core.historical_client = None;
        let select = self.clone();
        let (block, state) = utils::spawn_blocking_limited_with_cancel(
            core.evm_cfg.exec_limiter.clone(),
            move |_| {
                let state = select.debank_get_state_by_ctx_impl(ctx)?;
                let block = state
                    .block_info_arc()
                    .map_err(|e| database_rpc_err(e.to_string()))?;
                RpcResult::Ok((block, state))
            },
        )
        .await
        .map_err(|_| internal_rpc_err("estimate failed"))??;
        core.db.pin(block.header.clone(), state);
        let api = Api::new(core);
        let timestamp = overrides
            .as_ref()
            .and_then(|o| o.time)
            .unwrap_or(block.header.timestamp);
        let reserve = TempoHardfork::for_chain(api.inner.evm_cfg.cfg.chain_id, timestamp).is_t14();
        if reserve {
            request.other.remove("feePayerSignature");
            request.gas = request.gas.map(|gas| gas.saturating_sub(SPONSOR_GAS));
        }
        let fixed = DebankBlockContext {
            block_id: BlockId::Hash(block.header.hash.into()),
            block_type: BlockType::Equals,
        };
        let gas = DebankApiServer::estimate_gas(&api, request, Some(fixed), overrides).await?;
        Ok(if reserve {
            U256::from(gas.saturating_to::<u64>().saturating_add(SPONSOR_GAS))
        } else {
            gas
        })
    }

    pub(super) async fn tempo_simulate(
        &self,
        requests: Vec<CallRequest>,
        ctx: Option<DebankBlockContext>,
        overrides: Option<BlockOverrides>,
    ) -> RpcResult<DebankSimulateResp> {
        if self.inner.forward_simulate && self.inner.upstream_client.is_some() {
            return DebankApiServer::simulate_transactions(self, requests, ctx, overrides).await;
        }
        let api = self.execution();
        let local_ctx = ctx.clone();
        let local_overrides = overrides.clone();
        let local_requests = requests.clone();
        let result = utils::spawn_blocking_limited_with_cancel(
            self.inner.evm_cfg.exec_limiter.clone(),
            move |cancel| api.simulate_batch(local_requests, local_ctx, local_overrides, cancel),
        )
        .await
        .unwrap_or_else(|_| Err(internal_rpc_err("simulate transactions failed")));
        match result {
            Err(err) => match self.should_try_historical(&ctx) {
                Some(client) => client
                    .simulate_transactions(requests, ctx, overrides)
                    .await
                    .map_err(|remote| historical_error(err, remote)),
                None => Err(err),
            },
            ok => ok,
        }
    }

    fn simulate_batch(
        &self,
        requests: Vec<CallRequest>,
        ctx: Option<DebankBlockContext>,
        overrides: Option<BlockOverrides>,
        cancel: CancellationToken,
    ) -> RpcResult<DebankSimulateResp> {
        let state = self.debank_get_state_by_ctx_impl(ctx)?;
        let block = state
            .block_info_arc()
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let mut env = block_env_from_block(&block);
        let mut db = CacheDB::new(self.inner.wrap_storage(state));
        if let Some(overrides) = overrides {
            if let Some(header) =
                utils::apply_block_overrides(overrides, &mut db, &mut env, block.header.clone())
            {
                self.inner
                    .apply_pre_execution_changes(header, &env, &mut db)?;
            }
        }
        let mut stats = DebankSimulateStats {
            block_num: block.header.number,
            block_time: block.header.timestamp,
            block_hash: block.header.hash,
            success: true,
        };
        let mut results: Vec<DebankSingleSimulateResult> = Vec::with_capacity(requests.len());
        let mut next_log_index = 0;
        let mut trace_cfg = TracingInspectorConfig::default_parity()
            .set_record_logs(true)
            .set_steps(true);
        trace_cfg.record_opcodes_filter = Some(OpcodeFilter::new().enabled(OpCode::SSTORE));
        for (index, request) in requests.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(internal_rpc_err(
                    "simulate transactions cancelled by caller",
                ));
            }
            if let Some(failed) = results.last().filter(|r| r.code != 0) {
                results.push(failed.clone());
                continue;
            }
            let mut tx = self.inner.create_txn_env(
                &block,
                &env,
                request,
                &db,
                self.inner.evm_cfg.cfg.chain_id,
            )?;
            tx.set_stateful_simulation_context(block.header.hash, index as u64);
            let (execution, arena) = self
                .inner
                .inspect_tx_commit(&env, &mut db, trace_cfg.clone(), |i| i.into_traces(), tx)
                .map_err(|err| err.to_rpc_error())?;
            let hash = H256::random();
            let result = if TempoHardfork::for_chain(
                self.inner.evm_cfg.cfg.chain_id,
                env.timestamp.saturating_to(),
            )
            .is_t14()
            {
                events::simulation_result(hash, arena, execution, &mut next_log_index)
            } else {
                let (traces, events) = utils::build_debank_traces(hash, arena);
                DebankSingleSimulateResult {
                    traces,
                    events,
                    ..execution.into()
                }
            };
            stats.success &= result.code == 0;
            results.push(result);
        }
        Ok(DebankSimulateResp { stats, results })
    }
}
