use super::utils;
use crate::api::{DebankApiClient, DebankApiServer};
use crate::api_impl::core::Api;
use crate::api_impl::engine::{
    CallCache, CallRunner, EstimateHalt, EstimateTxError, Estimator, ExecEngine, ExecOutcome,
    TraceOutput, TraceRequest,
};
use crate::api_impl::historical_overload::{
    historical_rpc_overloaded_error, is_historical_rpc_overloaded,
};
use crate::error::{block_lookup_err, database_rpc_err, internal_rpc_err, rpc_error_with_code};

use alloy::rpc::types::state::StateOverride;
use alloy::sol_types::{decode_revert_reason, SolValue};
use jsonrpsee::{core::RpcResult, http_client::HttpClient};
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead, EvmStorageWrapper};
use leafage_evm_types::{
    Address, BlockId, BlockInfo, BlockNumberOrTag, BlockOverrides, BlockType, Bytes, CallRequest,
    DebankBlock, DebankBlockContext, DebankErrorCode, DebankMultiCallResp, DebankMultiCallStats,
    DebankSimulateResp, DebankSimulateStats, DebankSingleCallResult, DebankSingleSimulateResult,
    Header, JsonStorageKey, TransactionInfo, H256, KECCAK256_EMPTY, U256,
};
use revm::database::DatabaseRef;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;
use tracing::error;

pub(crate) fn estimate_gas_limit_cap(
    configured_rpc_cap: Option<u64>,
    consensus_cap: u64,
    block_gas_limit: u64,
) -> u64 {
    let rpc_cap = configured_rpc_cap
        .filter(|&cap| cap != 0)
        .unwrap_or(u64::MAX);
    consensus_cap.min(rpc_cap).min(block_gas_limit)
}

/// The estimate with the configured buffer applied (a percentage; it takes
/// effect above 100), kept within `cap`: a transaction sent with more gas than
/// the cap is rejected, however little of it it uses.
fn buffered_gas_estimate(estimate: u64, buffer: u64, cap: u64) -> u64 {
    if buffer <= 100 {
        return estimate;
    }
    let buffered = (estimate as u128 * buffer as u128) / 100;
    (buffered.min(u64::MAX as u128) as u64)
        .min(cap)
        .max(estimate)
}

pub const MIN_TRANSACTION_GAS: u64 = 21_000u64;

pub const CALL_STIPEND_GAS: u64 = 2_300;

pub const ESTIMATE_GAS_ERROR_RATIO: f64 = 0.015;

impl<C> Api<C> {
    pub fn new(core: C) -> Self {
        Self {
            inner: Arc::new(core),
        }
    }

    pub fn get_balance_from_state<StateDB>(state: StateDB, address: Address) -> RpcResult<U256>
    where
        StateDB: DatabaseRef,
    {
        let account = state
            .basic_ref(address.0.into())
            .map_err(|e| database_rpc_err(e.to_string()))?;
        let balance = account.map(|a| a.balance);
        Ok(balance.unwrap_or_default().into())
    }
}

impl<C> Api<C>
where
    C: ExecEngine,
    C::DB: EvmStorageRead + BlockIndex,
{
    pub(crate) fn should_try_historical(
        &self,
        block_ctx: &Option<DebankBlockContext>,
    ) -> Option<&HttpClient> {
        let client = self.inner.historical_client()?;

        if let Some(ctx) = block_ctx {
            match &ctx.block_id {
                BlockId::Hash(_) => Some(client),
                BlockId::Number(BlockNumberOrTag::Number(num)) => {
                    if self.inner.historical_height().map_or(false, |h| *num < h) {
                        Some(client)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        } else {
            None
        }
    }

    fn debank_version(&self) -> RpcResult<String> {
        Ok(self.inner.evm_cfg().version.clone())
    }

    pub(crate) fn debank_get_state_by_ctx_impl(
        &self,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<<C::DB as EvmStorageRead>::StateDB> {
        if block_ctx.is_none() {
            let state = self
                .inner
                .db()
                .state_at(BlockId::Number(BlockNumberOrTag::Latest))
                .map_err(|e| {
                    rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
                })?;
            return Ok(state.unwrap());
        }

        let block_ctx = block_ctx.unwrap();

        let state;

        if block_ctx.block_type == BlockType::Equals {
            state = self
                .inner
                .db()
                .state_at(block_ctx.block_id)
                .map_err(|e| block_lookup_err(block_ctx.block_id, e))?;
        } else {
            state = self
                .inner
                .db()
                .state_at(BlockId::Number(BlockNumberOrTag::Latest))
                .map_err(|e| {
                    rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
                })?;
        }
        if state.is_none() {
            if self.inner.evm_cfg().is_archive {
                return Err(rpc_error_with_code(
                    DebankErrorCode::InvalidBlockID as i32,
                    format!("block {:?} is invalid", block_ctx.block_id),
                ));
            } else {
                return Err(rpc_error_with_code(
                    DebankErrorCode::BlockNotFound as i32,
                    format!("block {:?} not found for state node", block_ctx.block_id),
                ));
            }
        }
        let state = state.unwrap();
        Ok(state)
    }

    fn debank_get_latest_block_inner(&self) -> RpcResult<DebankBlock> {
        let block = self
            .inner
            .db()
            .get_block_by_id_arc(BlockId::Number(BlockNumberOrTag::Latest))
            .map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?;

        let block = block.unwrap();
        Ok(block.into())
    }

    async fn debank_get_latest_block_impl(&self) -> RpcResult<DebankBlock> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| this.debank_get_latest_block_inner())
            .await
            .map_err(|_| internal_rpc_err("get latest block failed"))?
    }

    fn debank_get_block_by_height_inner(&self, height: U256) -> RpcResult<DebankBlock> {
        let number: u64 = height.try_into().map_err(|_| {
            rpc_error_with_code(
                DebankErrorCode::InvalidParams as i32,
                "block height out of range".to_string(),
            )
        })?;
        let block = self
            .inner
            .db()
            .get_block_by_id_arc(BlockId::Number(BlockNumberOrTag::Number(number)))
            .map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?;
        if block.is_none() {
            if let Some(block) = self.inner.block_zero_at(number) {
                return Ok(block.clone());
            }
            if self.inner.evm_cfg().is_archive {
                return Err(rpc_error_with_code(
                    DebankErrorCode::InvalidBlockID as i32,
                    format!("block height {:?} is invalid", height),
                ));
            } else {
                return Err(rpc_error_with_code(
                    DebankErrorCode::BlockNotFound as i32,
                    format!("block height {:?} not found for state node", height),
                ));
            }
        }

        let block = block.unwrap();
        Ok(block.into())
    }

    async fn debank_get_block_by_height_impl(&self, height: U256) -> RpcResult<DebankBlock> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| {
            this.debank_get_block_by_height_inner(height)
        })
        .await
        .map_err(|_| internal_rpc_err("get block by height failed"))?
    }

    fn debank_get_block_by_id_inner(&self, id: H256) -> RpcResult<DebankBlock> {
        let block = self
            .inner
            .db()
            .get_block_by_id_arc(BlockId::Hash(id.into()))
            .map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?;
        if block.is_none() {
            if self.inner.evm_cfg().is_archive {
                return Err(rpc_error_with_code(
                    DebankErrorCode::InvalidBlockID as i32,
                    format!("block id {:?} is invalid", id),
                ));
            } else {
                return Err(rpc_error_with_code(
                    DebankErrorCode::BlockNotFound as i32,
                    format!("block id {:?} not found", id),
                ));
            }
        }
        let block = block.unwrap();
        Ok(block.into())
    }

    async fn debank_get_block_by_id_impl(&self, id: H256) -> RpcResult<DebankBlock> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| this.debank_get_block_by_id_inner(id))
            .await
            .map_err(|_| internal_rpc_err("get block by id failed"))?
    }

    fn debank_get_address_nonce_inner(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<U256> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let state = self.inner.wrap_storage(state);
        let account = state.basic_ref(address.0.into()).map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        let nonce = account.map(|a| a.nonce);
        Ok(U256::from(nonce.unwrap_or_default()))
    }

    async fn debank_get_address_nonce_impl(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<U256> {
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.debank_get_address_nonce_inner(address, block_ctx)
        })
        .await
        .map_err(|_| internal_rpc_err("get address nonce failed"))?
    }

    fn debank_get_address_balance_inner(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<U256> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let state = self.inner.wrap_storage(state);
        let account = state.basic_ref(address.0.into()).map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        let balance = account.map(|a| a.balance);
        Ok(U256::from(balance.unwrap_or_default()))
    }

    async fn debank_get_address_balance_impl(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<U256> {
        // The virtual balance answers without any state read: don't
        // spend a state-read permit or a blocking-pool slot on it.
        if let Some(vb) = self.inner.virtual_balance() {
            return Ok(vb);
        }
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.debank_get_address_balance_inner(address, block_ctx)
        })
        .await
        .map_err(|_| internal_rpc_err("get address balance failed"))?
    }

    fn debank_get_storage_at_inner(
        &self,
        address: Address,
        index: H256,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<H256> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let state = self.inner.wrap_storage(state);
        let storage = state
            .storage_ref(address.0.into(), U256::from_be_bytes(index.into()))
            .map_err(|e| {
                database_rpc_err(format!(
                    "Failed to get storage at {:?} {:?}: {:?}",
                    address, index, e
                ))
            })?;
        let value: [u8; 32] = storage.to_be_bytes();
        Ok(value.into())
    }

    async fn debank_get_storage_at_impl(
        &self,
        address: Address,
        index: H256,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<H256> {
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.debank_get_storage_at_inner(address, index, block_ctx)
        })
        .await
        .map_err(|_| internal_rpc_err("get address storage failed"))?
    }

    fn debank_get_code_inner(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<Bytes> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let state = self.inner.wrap_storage(state);
        let account = state.basic_ref(address.0.into()).map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        if account.is_none() {
            return Ok(Bytes::new());
        } else {
            let account = account.unwrap();
            if account.code_hash.is_zero() || account.code_hash == KECCAK256_EMPTY {
                return Ok(Bytes::new());
            }
            let code = state.code_by_hash_ref(account.code_hash).map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?;
            Ok(code.original_bytes().0.clone().into())
        }
    }
    async fn debank_get_code_impl(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<Bytes> {
        let limiter = self.inner.evm_cfg().state_read_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |_token| {
            this.debank_get_code_inner(address, block_ctx)
        })
        .await
        .map_err(|_| internal_rpc_err("get address code failed"))?
    }

    fn debank_eth_erc20_handle<StateDB>(
        block_header: &Header,
        state: EvmStorageWrapper<StateDB>,
        request: CallRequest,
    ) -> DebankSingleCallResult
    where
        StateDB: leafage_evm_storage::StateDB,
    {
        if let Some(data) = request.input.input() {
            if data.len() < 4 {
                return DebankSingleCallResult {
                    code: DebankErrorCode::InvalidParams as i32, // tx arg error
                    err: "tx input less than 4 bytes".to_string(),
                    from_cache: false,
                    result: Default::default(),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            }
            // balanceOf
            if data[0..4] == [0x70, 0xa0, 0x82, 0x31] {
                // 4(selector) + 32(user addr)
                if data.len() < 36 {
                    return DebankSingleCallResult {
                        code: DebankErrorCode::InvalidParams as i32, // tx arg error
                        err: "".to_string(),
                        from_cache: false,
                        result: Default::default(),
                        gas_used: 0,
                        time_cost: 0.0,
                    };
                }

                let mut h160_bytes = [0u8; 20];
                h160_bytes.copy_from_slice(&data[16..36]);
                let user_addr = Address::from(h160_bytes);
                // get address's native balance
                let res = Self::get_balance_from_state(
                    state,
                    user_addr,
                )
                .unwrap_or_default();

                return DebankSingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from(res.abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x18, 0x16, 0x0d, 0xdd] {
                // totalSupply
                return DebankSingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from(U256::from(1u32).abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x31, 0x3c, 0xe5, 0x67] {
                // decimals
                return DebankSingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from(U256::from(18u32).abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x06, 0xfd, 0xde, 0x03]
                || data[0..4] == [0x95, 0xd8, 0x9b, 0x41]
            {
                // name, symbol. abi encoded of the string "ETH"
                return DebankSingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from("ETH".abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else if data[0..4] == [0x6c, 0x4b, 0x6e, 0x28] {
                let block_num = U256::from(block_header.number);
                let block_hash = block_header.hash;
                return DebankSingleCallResult {
                    code: 0,
                    err: "".to_string(),
                    from_cache: false,
                    result: Bytes::from((block_num, block_hash).abi_encode()),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            } else {
                return DebankSingleCallResult {
                    code: DebankErrorCode::MethodNotFound as i32,
                    err: "method not found".to_string(),
                    from_cache: false,
                    result: Default::default(),
                    gas_used: 0,
                    time_cost: 0.0,
                };
            }
        } else {
            return DebankSingleCallResult {
                code: DebankErrorCode::InvalidParams as i32, // tx arg error
                err: "tx input missing".to_string(),
                from_cache: false,
                result: Bytes::default(),
                gas_used: 0,
                time_cost: 0.0,
            };
        }
    }

    fn debank_single_call_from_state_impl_inner(
        &self,
        state: &<C::DB as EvmStorageRead>::StateDB,
        block: &BlockInfo,
        run: &mut CallRunner<'_>,
        request: CallRequest,
    ) -> RpcResult<DebankSingleCallResult> {
        let start = std::time::Instant::now();

        // Collect ERC20 token address if token_collector is enabled
        if let Some(collector) = self.inner.token_collector() {
            let to = request.to.and_then(|txkind| txkind.to().copied());
            let data = request.input.input().map(|d| d.as_ref()).unwrap_or(&[]);
            collector.maybe_collect_call(to, data);
        }

        if let Some(txkind) = request.to {
            if let Some(address) = txkind.to() {
                if *address == *utils::NATIVE_TOKEN_SENTINEL {
                    let mut res = Self::debank_eth_erc20_handle(
                        &block.header,
                        self.inner.wrap_storage(state.clone()),
                        request,
                    );
                    res.time_cost = start.elapsed().as_secs_f64();
                    return Ok(res);
                }
            }
        }
        let mut res: DebankSingleCallResult = match run(request) {
            Ok(result) => result.into_debank_call(),
            Err(err) => {
                if !err.call_scoped {
                    return Err(err.rpc);
                }
                let err = err.rpc;
                DebankSingleCallResult {
                    code: err.code(),
                    err: err.message().to_owned(),
                    ..Default::default()
                }
            }
        };
        res.time_cost = start.elapsed().as_secs_f64();
        Ok(res)
    }

    #[allow(clippy::too_many_arguments)]
    fn debank_multi_call_from_state_impl_inner(
        &self,
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
        state_override: Option<StateOverride>,
        fast_fail: bool,
        workers: usize,
        handle: tokio::runtime::Handle,
        cancel_token: CancellationToken,
    ) -> RpcResult<DebankMultiCallResp> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let block = state.block_info_arc().map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        let mut stats = DebankMultiCallStats {
            block_num: block.header.number,
            block_time: block.header.timestamp,
            block_hash: block.header.hash,
            success: true,
            cache_enabled: false,
        };
        // Block env, overrides and the request-scoped read cache are
        // shared by every call in this multicall: overrides apply once,
        // and repeated keys across calls skip the layered-state walk.
        let calls = self.inner.open_calls(
            state.clone(),
            &block,
            block_overrides,
            state_override,
            CallCache::Request,
            Some((&requests, &cancel_token)),
        )?;
        if workers > 1 {
            let results = self.debank_multi_call_parallel(
                &handle,
                &state,
                &block,
                calls,
                Arc::new(requests),
                fast_fail,
                workers,
                &cancel_token,
            )?;
            stats.success = results.iter().all(|res| res.code == 0);
            return Ok(DebankMultiCallResp { stats, results });
        }
        // run in sequence, on one executor for the whole multicall
        let results = self.inner.with_calls(calls, |run| {
            let mut results: Vec<DebankSingleCallResult> = vec![];
            for request in requests {
                if cancel_token.is_cancelled() {
                    return Err(internal_rpc_err(
                        "multicall cancelled by caller".to_string(),
                    ));
                }
                if fast_fail && !results.is_empty() && results.last().unwrap().code != 0 {
                    let res = results.last().unwrap().clone();
                    results.push(res);
                    continue;
                }
                let res =
                    self.debank_single_call_from_state_impl_inner(&state, &block, run, request)?;
                results.push(res);
            }
            Ok(results)
        })?;
        stats.success = results.iter().all(|res| res.code == 0);
        Ok(DebankMultiCallResp { stats, results })
    }

    /// One multicall worker: steals the next unclaimed request index
    /// until the list is exhausted, the caller cancelled, or a
    /// lower-index outcome (recorded in `stop_after`) makes further
    /// work pointless. `stop_after` is stored only after its slot is
    /// set, so an ordered scan hitting a skipped (empty) slot has
    /// always passed the populated slot that caused the skip.
    #[allow(clippy::too_many_arguments)]
    fn multicall_worker_loop(
        &self,
        state: &<C::DB as EvmStorageRead>::StateDB,
        block: &BlockInfo,
        calls: C::CallState,
        requests: &[CallRequest],
        slots: &[OnceLock<RpcResult<DebankSingleCallResult>>],
        next: &AtomicUsize,
        stop_after: &AtomicUsize,
        fast_fail: bool,
        cancel_token: &CancellationToken,
    ) {
        // A caught panic stores an `Err` and lowers `stop_after` to its index,
        // so this worker skips every later index and never calls `exec` again,
        // as `with_calls` requires.
        self.inner.with_calls(calls, |run| loop {
            let index = next.fetch_add(1, Ordering::SeqCst);
            if index >= requests.len() || cancel_token.is_cancelled() {
                break;
            }
            if stop_after.load(Ordering::SeqCst) < index {
                continue;
            }
            let res =
                self.multicall_run_call_catching_panic(state, block, run, requests[index].clone());
            let stops = match &res {
                Err(_) => true,
                Ok(res) => fast_fail && res.code != 0,
            };
            let _ = slots[index].set(res);
            if stops {
                stop_after.fetch_min(index, Ordering::SeqCst);
            }
        })
    }

    /// Runs one call of a parallel multicall, turning a panic into the
    /// `multi call failed` internal error the serial path reports when
    /// its blocking task panics. Catching it here keeps the panic from
    /// unwinding a worker: an unwinding parent would drop the exec
    /// permits while pooled workers are still executing, and would
    /// bypass the ordered post-scan that lets a lower-index fast_fail
    /// failure mask this call exactly as the serial loop does.
    fn multicall_run_call_catching_panic(
        &self,
        state: &<C::DB as EvmStorageRead>::StateDB,
        block: &BlockInfo,
        run: &mut CallRunner<'_>,
        request: CallRequest,
    ) -> RpcResult<DebankSingleCallResult> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.debank_single_call_from_state_impl_inner(state, block, run, request)
        })) {
            Ok(res) => res,
            Err(_) => {
                error!("multicall call panicked");
                Err(internal_rpc_err("multi call failed"))
            }
        }
    }

    /// Executes one multicall's calls on `workers` blocking-pool
    /// threads with atomic work stealing: `workers - 1` pooled tasks
    /// plus the current (already exec-permitted) blocking thread, so a
    /// parallel multicall occupies exactly the `workers` threads its
    /// permits account for, and per-request overhead is a pool wakeup
    /// rather than a thread spawn. Calls are independent (`transact`
    /// never commits), so this returns the same results as the serial
    /// loop apart from each call's wall-clock `time_cost`; the ordered
    /// post-scan reconstructs its exact semantics — the first per-call failure (in request order) is
    /// cloned over every later slot under fast_fail, and a
    /// transport-level `Err` aborts the whole request unless a
    /// lower-index fast_fail failure means the serial loop would never
    /// have executed that call. Under fast_fail execution is
    /// speculative: calls past a failure may already be running when
    /// it is discovered (their results are discarded), but workers
    /// stop picking up indexes beyond it. Every worker owns a copy of
    /// the prefetched call state, so threads share the warmed accounts
    /// and code but not each other's later reads.
    #[allow(clippy::too_many_arguments)]
    fn debank_multi_call_parallel(
        &self,
        handle: &tokio::runtime::Handle,
        state: &<C::DB as EvmStorageRead>::StateDB,
        block: &Arc<BlockInfo>,
        base: C::CallState,
        requests: Arc<Vec<CallRequest>>,
        fast_fail: bool,
        workers: usize,
        cancel_token: &CancellationToken,
    ) -> RpcResult<Vec<DebankSingleCallResult>> {
        let slots: Arc<Vec<OnceLock<RpcResult<DebankSingleCallResult>>>> =
            Arc::new((0..requests.len()).map(|_| OnceLock::new()).collect());
        let next = Arc::new(AtomicUsize::new(0));
        let stop_after = Arc::new(AtomicUsize::new(usize::MAX));
        // Per-worker gate: a pooled worker moves QUEUED -> STARTED when
        // it gets a thread, the parent moves QUEUED -> SKIPPED once it
        // has drained the work. Exactly one side wins, so the parent
        // never waits on a worker that has no thread (a saturated
        // blocking pool could only run it after this thread returns,
        // which would deadlock the pool), and a skipped worker does
        // nothing if the pool runs it later.
        const QUEUED: u8 = 0;
        const STARTED: u8 = 1;
        const SKIPPED: u8 = 2;
        let gates: Vec<Arc<AtomicU8>> = (1..workers)
            .map(|_| Arc::new(AtomicU8::new(QUEUED)))
            .collect();
        let joins: Vec<_> = gates
            .iter()
            .map(|gate| {
                let gate = gate.clone();
                let this = self.clone();
                let state = state.clone();
                let block = block.clone();
                let calls = base.clone();
                let requests = requests.clone();
                let slots = slots.clone();
                let next = next.clone();
                let stop_after = stop_after.clone();
                let cancel_token = cancel_token.clone();
                handle.spawn_blocking(move || {
                    if gate
                        .compare_exchange(QUEUED, STARTED, Ordering::SeqCst, Ordering::SeqCst)
                        .is_err()
                    {
                        return;
                    }
                    this.multicall_worker_loop(
                        &state,
                        &block,
                        calls,
                        &requests,
                        &slots,
                        &next,
                        &stop_after,
                        fast_fail,
                        &cancel_token,
                    )
                })
            })
            .collect();
        self.multicall_worker_loop(
            state,
            block.as_ref(),
            base.clone(),
            &requests,
            &slots,
            &next,
            &stop_after,
            fast_fail,
            cancel_token,
        );
        // The parent has drained the index space (or stopped on
        // cancel / a known failure), so a worker still QUEUED has
        // nothing left to do: skip it and drop its handle rather than
        // wait for a thread it may never get. `abort` additionally lets
        // the pool discard it unrun; it is a no-op for a STARTED worker,
        // which owns its thread and is joined so every slot write is
        // complete before the scan below.
        let started: Vec<_> = joins
            .into_iter()
            .zip(&gates)
            .filter_map(|(join, gate)| {
                if gate
                    .compare_exchange(QUEUED, SKIPPED, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    join.abort();
                    None
                } else {
                    Some(join)
                }
            })
            .collect();
        handle.block_on(async {
            for join in started {
                if let Err(err) = join.await {
                    error!("multicall worker task failed: {err:?}");
                }
            }
        });
        if cancel_token.is_cancelled() {
            return Err(internal_rpc_err(
                "multicall cancelled by caller".to_string(),
            ));
        }
        // Every started worker is joined, so all slot writes are
        // visible. A skipped worker's closure may still hold its Arc
        // clones until the pool discards it, so the slots are read in
        // place rather than unwrapped. A panicked worker leaves unset
        // slots, which the serial catch-up below re-runs.
        let mut results = Vec::with_capacity(requests.len());
        let mut fill: Option<DebankSingleCallResult> = None;
        for (index, slot) in slots.iter().enumerate() {
            if let Some(fill) = &fill {
                results.push(fill.clone());
                continue;
            }
            let res = match slot.get() {
                Some(res) => res.clone(),
                // Unreachable by the stop_after invariant above; serial
                // catch-up keeps the scan total rather than trusting it.
                None => self.inner.with_calls(base.clone(), |run| {
                    self.multicall_run_call_catching_panic(
                        state,
                        block,
                        run,
                        requests[index].clone(),
                    )
                }),
            };
            let res = res?;
            if fast_fail && res.code != 0 {
                fill = Some(res.clone());
            }
            results.push(res);
        }
        Ok(results)
    }

    pub async fn contract_multi_call_impl(
        &self,
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
        state_override: Option<StateOverride>,
        fast_fail: Option<bool>,
        use_parallel: Option<bool>,
        _disable_cache: Option<bool>,
    ) -> RpcResult<DebankMultiCallResp> {
        let evm_cfg = self.inner.evm_cfg();
        let limiter = evm_cfg.exec_limiter.clone();
        // Parallel execution needs the server knob on and the client
        // not explicitly opting out; an absent use_parallel follows the
        // server default. One permit is held per worker thread.
        let workers = if evm_cfg.multicall_parallelism > 1
            && requests.len() > 1
            && use_parallel.unwrap_or(true)
        {
            evm_cfg.multicall_parallelism.min(requests.len())
        } else {
            1
        };
        let this = self.clone();
        let handle = tokio::runtime::Handle::current();
        utils::spawn_blocking_limited_many_with_cancel(limiter, workers as u32, move |token| {
            this.debank_multi_call_from_state_impl_inner(
                requests,
                block_ctx,
                block_overrides,
                state_override,
                fast_fail.unwrap_or_default(),
                workers,
                handle,
                token,
            )
        })
        .await
        .inspect_err(|err| error!("Failed to spawn contract_multi_call result: {:?}", err))
        .map_err(|_| internal_rpc_err("multi call failed"))?
    }

    async fn debank_simulate_transactions_impl(
        &self,
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<DebankSimulateResp> {
        let limiter = self.inner.evm_cfg().exec_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |token| {
            this.debank_simulate_transactions_impl_inner(
                requests,
                block_ctx,
                block_overrides,
                token,
            )
        })
        .await
        .inspect_err(|err| error!("Failed to spawn simulate_transactions result: {:?}", err))
        .map_err(|_| internal_rpc_err("simulate transactions failed"))?
    }

    fn debank_simulate_transactions_impl_inner(
        &self,
        txs: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
        cancel_token: CancellationToken,
    ) -> RpcResult<DebankSimulateResp> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let block = state.block_info_arc().map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        let mut stats = DebankSimulateStats {
            block_num: block.header.number,
            block_time: block.header.timestamp,
            block_hash: block.header.hash,
            success: true,
        };
        let mut sim = self.inner.open_simulation(state, &block, block_overrides)?;
        if let Some(native) = self.inner.simulate_natively(&mut sim, &txs, &cancel_token) {
            let (results, success) = native?;
            stats.success = success;
            return Ok(DebankSimulateResp { stats, results });
        }
        let mut tx_index: u64 = 0;
        let mut results: Vec<DebankSingleSimulateResult> = Vec::new();

        for tx in txs {
            if cancel_token.is_cancelled() {
                return Err(internal_rpc_err(
                    "simulate transactions cancelled by caller".to_string(),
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
            if let Some(last_res) = results.last() {
                if last_res.code != 0 {
                    results.push(last_res.clone());
                    continue;
                }
            }
            let (exec_res, trace) = self.inner.simulate(
                &mut sim,
                tx,
                tx_info.index,
                TraceRequest::Debank {
                    tx_hash: tx_info.hash.unwrap(),
                },
            )?;
            let TraceOutput::Debank(traces, events) = trace else {
                unreachable!("a DeBank trace request returns DeBank traces");
            };
            let mut pre_res = exec_res.into_debank_simulate();
            pre_res.traces = traces;
            pre_res.events = events;
            if pre_res.code != 0 {
                stats.success = false;
            }
            results.push(pre_res);
        }
        Ok(DebankSimulateResp { stats, results })
    }

    fn debank_estimate_gas_inner(
        &self,
        mut request: CallRequest,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
        cancel_token: CancellationToken,
    ) -> RpcResult<U256> {
        let state = self.debank_get_state_by_ctx_impl(block_ctx)?;
        let block = state.block_info_arc().map_err(|e| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
        })?;
        // set nonce to None so that the correct nonce is chosen by the EVM
        request.nonce = None;
        // Keep a copy of gas related request values
        let tx_request_gas_limit = request.gas;
        let token = cancel_token.clone();
        self.inner.estimate(
            state,
            &block,
            block_overrides,
            request,
            cancel_token,
            |est| self.debank_estimate_gas_search(est, tx_request_gas_limit, &token),
        )
    }

    fn debank_estimate_gas_search(
        &self,
        est: &mut dyn Estimator,
        tx_request_gas_limit: Option<u64>,
        cancel_token: &CancellationToken,
    ) -> RpcResult<U256> {
        let max_gas_limit = est.max_gas_limit();
        let mut highest_gas_limit = tx_request_gas_limit
            .map(|tx_gas_limit| tx_gas_limit.min(max_gas_limit))
            .unwrap_or(max_gas_limit);
        if est.is_transfer_to_no_code() {
            if let Ok(exec_res) = est.run(MIN_TRANSACTION_GAS) {
                if exec_res.is_success() {
                    let l1_overhead = est.l1_overhead(MIN_TRANSACTION_GAS);
                    return Ok(U256::from(MIN_TRANSACTION_GAS.saturating_add(l1_overhead)));
                }
            }
        }
        if let Some(gas_limit) = est.gas_allowance()? {
            highest_gas_limit = highest_gas_limit.min(gas_limit);
        }
        let gas_limit = est.gas_limit().min(highest_gas_limit);

        let res = est.run(gas_limit).map_err(|e| e.rpc)?;

        let gas_refund = match &res {
            ExecOutcome::Success { refunded, .. } => *refunded,
            ExecOutcome::Halt { halt, .. } => {
                return Err(rpc_error_with_code(
                    halt.debank_code,
                    format!("Halted: {}", halt.reason),
                ));
            }
            ExecOutcome::Revert { output, .. } => {
                let reason = decode_revert_reason(output).unwrap_or("execution revert".to_string());
                return Err(rpc_error_with_code(
                    DebankErrorCode::EvmRevert as i32,
                    reason,
                ));
            }
        };

        highest_gas_limit = gas_limit;
        let mut gas_used = res.gas_used();
        let mut lowest_gas_limit = gas_used.saturating_sub(1);

        let optimistic_gas_limit = (gas_used + gas_refund + CALL_STIPEND_GAS) * 64 / 63;

        if optimistic_gas_limit < highest_gas_limit {
            let res = est.run(optimistic_gas_limit).map_err(|e| e.rpc)?;
            gas_used = res.gas_used();
            update_estimated_gas_range(
                &res,
                optimistic_gas_limit,
                &mut highest_gas_limit,
                &mut lowest_gas_limit,
            )?;
        };

        // Pick a point that's close to the estimated gas
        let mut mid_gas_limit = std::cmp::min(
            gas_used * 3,
            ((highest_gas_limit as u128 + lowest_gas_limit as u128) / 2) as u64,
        );

        // https://github.com/paradigmxyz/reth/pull/16413
        while (lowest_gas_limit + 1) < highest_gas_limit {
            if cancel_token.is_cancelled() {
                return Err(internal_rpc_err(
                    "estimate gas cancelled by caller".to_string(),
                ));
            }
            if (highest_gas_limit - lowest_gas_limit) as f64 / (highest_gas_limit as f64)
                < ESTIMATE_GAS_ERROR_RATIO
            {
                break;
            };

            match est.run(mid_gas_limit) {
                Err(e) => match e.estimate {
                    Some(EstimateTxError::LowerHigh) => {
                        highest_gas_limit = mid_gas_limit;
                    }
                    Some(EstimateTxError::RaiseLow) => {
                        lowest_gas_limit = mid_gas_limit;
                    }
                    Some(EstimateTxError::Invalid(e)) => {
                        return Err(rpc_error_with_code(
                            DebankErrorCode::EvmFailed as i32,
                            format!("Invalid transaction: {}", e),
                        ))
                    }
                    None => return Err(e.rpc),
                },
                Ok(res) => {
                    update_estimated_gas_range(
                        &res,
                        mid_gas_limit,
                        &mut highest_gas_limit,
                        &mut lowest_gas_limit,
                    )?;
                }
            };

            mid_gas_limit = ((highest_gas_limit as u128 + lowest_gas_limit as u128) / 2) as u64;
        }

        let final_gas = buffered_gas_estimate(
            highest_gas_limit,
            self.inner.evm_cfg().estimate_gas_buffer,
            max_gas_limit,
        );

        let l1_overhead = est.l1_overhead(final_gas);

        Ok(U256::from(final_gas.saturating_add(l1_overhead)))
    }

    async fn debank_estimate_gas_impl(
        &self,
        request: CallRequest,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<U256> {
        let limiter = self.inner.evm_cfg().exec_limiter.clone();
        let this = self.clone();
        utils::spawn_blocking_limited_with_cancel(limiter, move |token| {
            this.debank_estimate_gas_inner(request, block_ctx, block_overrides, token)
        })
        .await
        .inspect_err(|err| error!("Failed to spawn debank_estimate result: {:?}", err))
        .map_err(|_| internal_rpc_err("estimate failed".to_string()))?
    }

    fn block_is_valid_inner(&self, id: H256) -> RpcResult<bool> {
        let block = self
            .inner
            .db()
            .get_block_by_id_arc(BlockId::Hash(id.into()))
            .map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?;
        if block.is_none() {
            if self.inner.evm_cfg().is_archive {
                return Ok(false);
            } else {
                return Err(rpc_error_with_code(
                    DebankErrorCode::BlockNotFound as i32,
                    "block not found".to_string(),
                ));
            }
        }

        let block = block.unwrap();
        let canonical_block = self
            .inner
            .db()
            .get_block_by_id(BlockId::Number(BlockNumberOrTag::Number(
                block.header.number,
            )))
            .map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?;
        if canonical_block.is_none() {
            return Ok(false);
        }
        Ok(block.header.hash == canonical_block.unwrap().header.hash)
    }

    async fn block_is_valid_impl(&self, id: H256) -> RpcResult<bool> {
        let this = self.clone();
        utils::spawn_blocking_with_cancel(move |_token| this.block_is_valid_inner(id))
            .await
            .map_err(|_| internal_rpc_err("block is valid failed"))?
    }
}

#[cfg(test)]
mod tests {
    use super::{buffered_gas_estimate, estimate_gas_limit_cap};

    #[test]
    fn the_estimate_buffer_stays_within_the_gas_cap() {
        // No buffer at or below 100 percent.
        assert_eq!(buffered_gas_estimate(100_000, 0, 16_777_216), 100_000);
        assert_eq!(buffered_gas_estimate(100_000, 100, 16_777_216), 100_000);
        assert_eq!(buffered_gas_estimate(100_000, 120, 16_777_216), 120_000);
        // 16M with a 20% buffer is 19.2M, above the EIP-7825 cap.
        assert_eq!(
            buffered_gas_estimate(16_000_000, 120, 16_777_216),
            16_777_216
        );
        assert_eq!(buffered_gas_estimate(u64::MAX, 200, u64::MAX), u64::MAX);
    }

    #[test]
    fn zero_rpc_gas_cap_is_unlimited_but_consensus_and_block_caps_still_apply() {
        assert_eq!(
            estimate_gas_limit_cap(Some(0), u64::MAX, 30_000_000),
            30_000_000
        );
        assert_eq!(
            estimate_gas_limit_cap(Some(0), 16_777_216, 30_000_000),
            16_777_216
        );
        assert_eq!(
            estimate_gas_limit_cap(Some(25_000_000), u64::MAX, 30_000_000),
            25_000_000
        );
    }
}

#[inline]
fn update_estimated_gas_range(
    result: &ExecOutcome,
    tx_gas_limit: u64,
    highest_gas_limit: &mut u64,
    lowest_gas_limit: &mut u64,
) -> RpcResult<()> {
    match result {
        ExecOutcome::Success { .. } => {
            // Cap the highest gas limit with the succeeding gas limit.
            *highest_gas_limit = tx_gas_limit;
        }
        ExecOutcome::Revert { .. } => {
            // Increase the lowest gas limit.
            *lowest_gas_limit = tx_gas_limit;
        }
        ExecOutcome::Halt { halt, .. } => match &halt.estimate {
            EstimateHalt::RaiseLow => {
                *lowest_gas_limit = tx_gas_limit;
            }
            EstimateHalt::Fail { code, message } => {
                return Err(rpc_error_with_code(*code, message.clone()))
            }
        },
    };

    Ok(())
}

/// Shared message shape for "local failed, historical also failed".
/// blockx_stateReadBatch item errors reuse it so batch and single
/// requests stay byte-identical on this path.
#[inline]
pub(crate) fn combine_error_message(
    local_message: &str,
    historical_err: &jsonrpsee::core::ClientError,
) -> String {
    format!(
        "Local error: {}; Historical RPC error: {}",
        local_message, historical_err
    )
}

#[inline]
fn combine_errors(
    local_err: jsonrpsee::types::ErrorObjectOwned,
    historical_err: jsonrpsee::core::ClientError,
) -> jsonrpsee::types::ErrorObjectOwned {
    rpc_error_with_code(
        local_err.code(),
        combine_error_message(local_err.message(), &historical_err),
    )
}

#[inline]
fn map_historical_error(
    local_err: Option<jsonrpsee::types::ErrorObjectOwned>,
    historical_err: jsonrpsee::core::ClientError,
) -> jsonrpsee::types::ErrorObjectOwned {
    if is_historical_rpc_overloaded(&historical_err) {
        return historical_rpc_overloaded_error();
    }

    match local_err {
        Some(local_err) => combine_errors(local_err, historical_err),
        None => rpc_error_with_code(
            DebankErrorCode::InternalError as i32,
            format!("Historical RPC error: {}", historical_err),
        ),
    }
}

#[inline]
fn map_upstream_error(err: jsonrpsee::core::ClientError) -> jsonrpsee::types::ErrorObjectOwned {
    if is_historical_rpc_overloaded(&err) {
        return historical_rpc_overloaded_error();
    }

    match err {
        jsonrpsee::core::ClientError::Call(err_obj) => err_obj,
        other => rpc_error_with_code(
            DebankErrorCode::InternalError as i32,
            format!("Upstream RPC error: {}", other),
        ),
    }
}

#[async_trait::async_trait]
impl<C> DebankApiServer for Api<C>
where
    C: ExecEngine,
    C::DB: EvmStorageRead + BlockIndex,
{
    async fn version(&self) -> RpcResult<String> {
        self.debank_version()
    }

    async fn get_address_nonce(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<U256> {
        match self
            .debank_get_address_nonce_impl(address, block_ctx.clone())
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client
                        .get_address_nonce(address, block_ctx)
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn get_address_balance(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<U256> {
        match self
            .debank_get_address_balance_impl(address, block_ctx.clone())
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client
                        .get_address_balance(address, block_ctx)
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn get_address_code(
        &self,
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<Bytes> {
        match self.debank_get_code_impl(address, block_ctx.clone()).await {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client.get_address_code(address, block_ctx).await {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn get_storage_at(
        &self,
        address: Address,
        position: JsonStorageKey,
        block_ctx: Option<DebankBlockContext>,
    ) -> RpcResult<H256> {
        match self
            .debank_get_storage_at_impl(address, position.as_b256(), block_ctx.clone())
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client
                        .get_storage_at(address, position, block_ctx)
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn contract_multi_call(
        &self,
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
        state_override: Option<StateOverride>,
        fast_fail: Option<bool>,
        use_parallel: Option<bool>,
        disable_cache: Option<bool>,
    ) -> RpcResult<DebankMultiCallResp> {
        match self
            .contract_multi_call_impl(
                requests.clone(),
                block_ctx.clone(),
                block_overrides.clone(),
                state_override.clone(),
                fast_fail,
                use_parallel,
                disable_cache,
            )
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client
                        .contract_multi_call(
                            requests,
                            block_ctx,
                            block_overrides,
                            state_override,
                            fast_fail,
                            use_parallel,
                            disable_cache,
                        )
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn simulate_transactions(
        &self,
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<DebankSimulateResp> {
        if self.inner.forward_simulate() {
            if let Some(upstream_client) = self.inner.upstream_client() {
                return upstream_client
                    .simulate_transactions(requests, block_ctx, block_overrides)
                    .await
                    .map_err(map_upstream_error);
            }
        }
        match self
            .debank_simulate_transactions_impl(
                requests.clone(),
                block_ctx.clone(),
                block_overrides.clone(),
            )
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client
                        .simulate_transactions(requests, block_ctx, block_overrides)
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn get_latest_block(&self) -> RpcResult<DebankBlock> {
        self.debank_get_latest_block_impl().await
    }

    async fn get_block_by_height(&self, height: U256) -> RpcResult<DebankBlock> {
        let block_number: u64 = height.try_into().map_err(|_| {
            rpc_error_with_code(
                DebankErrorCode::InvalidParams as i32,
                "block height out of range".to_string(),
            )
        })?;

        if self.inner.historical_client().is_some()
            && self
                .inner
                .historical_height()
                .map_or(false, |h| block_number < h)
        {
            if let Some(historical_client) = self.inner.historical_client() {
                return historical_client
                    .get_block_by_height(height)
                    .await
                    .or_else(|error| {
                        let placeholder = self.inner.block_zero_at(block_number);
                        match (&error, placeholder) {
                            (jsonrpsee::core::ClientError::Call(err), Some(block))
                                if err.code() == DebankErrorCode::BlockNotFound as i32
                                    || err.code() == DebankErrorCode::InvalidBlockID as i32 =>
                            {
                                Ok(block.clone())
                            }
                            _ => Err(map_historical_error(None, error)),
                        }
                    });
            }
        }

        self.debank_get_block_by_height_impl(height).await
    }

    async fn get_block_by_id(&self, id: H256) -> RpcResult<DebankBlock> {
        match self.debank_get_block_by_id_impl(id).await {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.inner.historical_client() {
                    match historical_client.get_block_by_id(id).await {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn block_is_valid(&self, id: H256) -> RpcResult<bool> {
        match self.block_is_valid_impl(id).await {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.inner.historical_client() {
                    match historical_client.block_is_valid(id).await {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }

    async fn estimate_gas(
        &self,
        request: CallRequest,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<U256> {
        if self.inner.forward_estimategas() {
            if let Some(upstream_client) = self.inner.upstream_client() {
                return upstream_client
                    .estimate_gas(request, block_ctx, block_overrides)
                    .await
                    .map_err(map_upstream_error);
            }
        }
        match self
            .debank_estimate_gas_impl(request.clone(), block_ctx.clone(), block_overrides.clone())
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(historical_client) = self.should_try_historical(&block_ctx) {
                    match historical_client
                        .estimate_gas(request, block_ctx, block_overrides)
                        .await
                    {
                        Ok(result) => Ok(result),
                        Err(historical_err) => Err(map_historical_error(Some(err), historical_err)),
                    }
                } else {
                    Err(err)
                }
            }
        }
    }
}
