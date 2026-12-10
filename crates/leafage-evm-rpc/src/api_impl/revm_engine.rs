//! [`ExecEngine`] on revm: wraps a chain's [`ApiCore`] implementation.

use crate::api_impl::core::{
    Api, ApiBase, ApiCore, EvmCfg, EvmExecutor, GasFeeHandler, GetHaltReason, GetTransactionError,
    ToJsonRpcError, TxSetter,
};
use crate::api_impl::debank::estimate_gas_limit_cap;
use crate::api_impl::engine::{
    CallCache, CallRunner, EstimateHalt, EstimateTxError, Estimator, ExecEngine, ExecError,
    ExecOutcome, HaltInfo, StateOf, TraceOutput, TraceRequest,
};
use crate::api_impl::token_collector::TokenCollector;
use crate::api_impl::utils::{self, build_debank_traces};
use crate::error::{internal_rpc_err, rpc_error_with_code};
use alloy::rpc::types::trace::geth::GethDefaultTracingOptions;
use jsonrpsee::core::RpcResult;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_storage::{EvmStorageRead, EvmStorageWrapper};
use leafage_evm_types::{
    block_env_from_block, Address, BlockEnv, BlockId, BlockInfo, BlockNumberOrTag, BlockOverrides,
    CallRequest, DebankBlock, DebankErrorCode, DebankSingleSimulateResult, PreErrorCode,
    StateOverride, H256, KECCAK256_EMPTY, U256,
};
use revm::bytecode::OpCode;
use revm::context::result::{EVMError, ExecutionResult, HaltReason, InvalidTransaction};
use revm::context::{TransactTo, Transaction as TransactionTrait};
use revm::database::{CacheDB, DatabaseRef, DbAccount};
use revm::primitives::hardfork::SpecId as EthSpecId;
use revm_inspectors::tracing::{OpcodeFilter, TracingInspectorConfig};
use std::fmt::Debug;
use std::ops::Deref;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Runs a chain's revm implementation behind [`ExecEngine`].
pub(crate) struct RevmEngine<C>(pub(crate) C);

impl<C> Api<RevmEngine<C>> {
    pub(crate) fn revm(core: C) -> Self {
        Api::new(RevmEngine(core))
    }
}

impl<C> Deref for RevmEngine<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.0
    }
}

impl<C: ApiBase> ApiBase for RevmEngine<C> {
    type DB = C::DB;
    type SpecId = C::SpecId;
    type CustomCfg = C::CustomCfg;

    fn db(&self) -> &Self::DB {
        self.0.db()
    }

    fn evm_cfg(&self) -> &EvmCfg<Self::SpecId, Self::CustomCfg> {
        self.0.evm_cfg()
    }

    fn historical_client(&self) -> Option<&HttpClient> {
        self.0.historical_client()
    }

    fn historical_height(&self) -> Option<u64> {
        self.0.historical_height()
    }

    fn block_zero_at(&self, height: u64) -> Option<&DebankBlock> {
        self.0.block_zero_at(height)
    }

    fn upstream_client(&self) -> Option<&HttpClient> {
        self.0.upstream_client()
    }

    fn forward_simulate(&self) -> bool {
        self.0.forward_simulate()
    }

    fn forward_estimategas(&self) -> bool {
        self.0.forward_estimategas()
    }

    fn token_collector(&self) -> Option<&TokenCollector> {
        self.0.token_collector()
    }
}

type Wrapped<C> = EvmStorageWrapper<StateOf<C>>;

pub(crate) struct RevmCalls<S> {
    block: Arc<BlockInfo>,
    block_env: BlockEnv,
    db: RevmCallDb<S>,
}

enum RevmCallDb<S> {
    Plain(EvmStorageWrapper<S>),
    Overlay(CacheDB<EvmStorageWrapper<S>>),
    Request(CacheDB<EvmStorageWrapper<S>>),
}

impl<S: Clone> Clone for RevmCalls<S> {
    fn clone(&self) -> Self {
        Self {
            block: self.block.clone(),
            block_env: self.block_env.clone(),
            db: match &self.db {
                RevmCallDb::Plain(db) => RevmCallDb::Plain(db.clone()),
                RevmCallDb::Overlay(db) => RevmCallDb::Overlay(db.clone()),
                RevmCallDb::Request(db) => RevmCallDb::Request(db.clone()),
            },
        }
    }
}

pub(crate) struct RevmSimulation<S> {
    block: Arc<BlockInfo>,
    block_env: BlockEnv,
    db: CacheDB<EvmStorageWrapper<S>>,
}

// Outside the generic fn so the concrete `From<HaltReason>` impl is used.
fn base_halt_code(reason: HaltReason) -> i32 {
    DebankErrorCode::from(reason) as i32
}

fn halt_info<R>(reason: &R) -> HaltInfo
where
    R: Debug + Clone + GetHaltReason,
    DebankErrorCode: From<R>,
    PreErrorCode: From<R>,
{
    let estimate = match reason.get_halt_reason() {
        Some(HaltReason::OutOfGas(_)) | Some(HaltReason::InvalidFEOpcode) => EstimateHalt::RaiseLow,
        Some(err) => EstimateHalt::Fail {
            code: base_halt_code(err.clone()),
            message: format!("Halted: {:?}", err),
        },
        None => EstimateHalt::Fail {
            code: DebankErrorCode::EvmFailed as i32,
            message: "Halted: UnKnown".to_string(),
        },
    };
    HaltInfo {
        reason: format!("{:?}", reason),
        debank_code: DebankErrorCode::from(reason.clone()) as i32,
        pre_code: PreErrorCode::from(reason.clone()) as i64,
        estimate,
    }
}

fn outcome<R>(result: ExecutionResult<R>) -> ExecOutcome
where
    R: Debug + Clone + GetHaltReason,
    DebankErrorCode: From<R>,
    PreErrorCode: From<R>,
{
    match result {
        ExecutionResult::Success {
            gas, logs, output, ..
        } => ExecOutcome::Success {
            gas_used: gas.tx_gas_used(),
            refunded: gas.inner_refunded(),
            output: output.into_data(),
            logs,
        },
        ExecutionResult::Revert { gas, output, .. } => ExecOutcome::Revert {
            gas_used: gas.tx_gas_used(),
            output,
        },
        ExecutionResult::Halt { reason, gas, .. } => ExecOutcome::Halt {
            gas_used: gas.tx_gas_used(),
            halt: halt_info(&reason),
        },
    }
}

fn exec_error<DBError, T>(err: EVMError<DBError, T>) -> ExecError
where
    DBError: std::error::Error,
    T: ToJsonRpcError + GetTransactionError + std::fmt::Display,
{
    // Classic capability failures abort this EVM execution, including
    // nested calls, but must not discard unrelated multicall results.
    let call_scoped = matches!(&err, EVMError::Transaction(_))
        || matches!(&err, EVMError::Custom(message)
            if message.starts_with("Arbitrum Classic:")
                && !message.starts_with("Arbitrum Classic: invalid "));
    let estimate = err.get_transaction_error().map(|invalid| match invalid {
        InvalidTransaction::CallerGasLimitMoreThanBlock
        | InvalidTransaction::TxGasLimitGreaterThanCap { .. } => EstimateTxError::LowerHigh,
        InvalidTransaction::CallGasCostMoreThanGasLimit { .. }
        | InvalidTransaction::GasFloorMoreThanGasLimit { .. } => EstimateTxError::RaiseLow,
        e => EstimateTxError::Invalid(format!("{:?}", e)),
    });
    ExecError {
        rpc: err.to_rpc_error(),
        call_scoped,
        estimate,
    }
}

impl<C> RevmEngine<C>
where
    C: ApiCore,
    C::DB: EvmStorageRead,
    C::TransactionError: ToJsonRpcError + GetTransactionError,
    C::EvmHaltReason: Debug + Clone + GetHaltReason,
    DebankErrorCode: From<C::EvmHaltReason>,
    PreErrorCode: From<C::EvmHaltReason>,
{
    /// Builds and executes one read-only call on `db`.
    fn call_on<DB>(
        &self,
        block: &BlockInfo,
        block_env: &BlockEnv,
        db: DB,
        request: CallRequest,
    ) -> Result<ExecOutcome, ExecError>
    where
        DB: DatabaseRef + Debug + Clone,
        DB::Error: Sync + Send + 'static,
    {
        let tx = self
            .0
            .create_txn_env(
                block,
                block_env,
                request,
                db.clone(),
                self.0.evm_cfg().cfg.chain_id,
            )
            .map_err(ExecError::request)?;
        self.0
            .transact(block_env, db, tx)
            .map(outcome)
            .map_err(exec_error)
    }

    /// Warms `cache_db` with every call's `from`/`to` account and the
    /// deduplicated contract code behind them, using one batched read
    /// per kind instead of a layered-state walk per first touch during
    /// the serial call loop. Entries already in the cache (state
    /// overrides, block overrides) are never replaced, the native-token
    /// sentinel is skipped because its calls bypass the EVM, and any
    /// prefetch error is dropped so the affected keys fall back to the
    /// on-demand scalar path with its unchanged per-call error text.
    /// Nonexistent accounts get a negative cache entry — without it the
    /// call loop would re-read them through the scalar path, making the
    /// prefetch a net extra read for fresh addresses.
    fn prefetch_multi_call_accounts(
        requests: &[CallRequest],
        cache_db: &mut CacheDB<Wrapped<C>>,
        cancel_token: &CancellationToken,
    ) {
        // leafage-py chunks multicalls at 20 calls, so real traffic
        // always fits this window; on oversized batches the tail keeps
        // lazy on-demand reads instead of growing the eager work done
        // ahead of the loop's fast_fail / cancellation checks.
        const MAX_PREFETCH_CALLS: usize = 32;
        let mut addresses: Vec<Address> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for request in requests.iter().take(MAX_PREFETCH_CALLS) {
            let to = request.to.and_then(|txkind| txkind.to().copied());
            for address in request.from.into_iter().chain(to) {
                if address == *utils::NATIVE_TOKEN_SENTINEL {
                    continue;
                }
                if !cache_db.cache.accounts.contains_key(&address) && seen.insert(address) {
                    addresses.push(address);
                }
            }
        }
        if addresses.is_empty() {
            return;
        }
        let Ok(infos) = cache_db.db.basic_many_ref(&addresses) else {
            return;
        };
        if cancel_token.is_cancelled() {
            return;
        }
        let mut code_hashes: Vec<H256> = Vec::new();
        let mut seen_hashes = std::collections::HashSet::new();
        for info in infos.iter().flatten() {
            let code_hash = info.code_hash;
            if code_hash.is_zero() || code_hash == KECCAK256_EMPTY {
                continue;
            }
            if !cache_db.cache.contracts.contains_key(&code_hash) && seen_hashes.insert(code_hash) {
                code_hashes.push(code_hash);
            }
        }
        if !code_hashes.is_empty() {
            if let Ok(codes) = cache_db.db.code_by_hash_many_ref(&code_hashes) {
                for (code_hash, code) in code_hashes.into_iter().zip(codes) {
                    cache_db.cache.contracts.insert(code_hash, code);
                }
            }
        }
        for (address, info) in addresses.into_iter().zip(infos) {
            // Mirrors `CacheDB::load_account`'s construction byte for
            // byte: `insert_account_info` would rewrite a raw zero
            // `code_hash` to `KECCAK_EMPTY`, making prefetched accounts
            // observably differ from lazily loaded ones (e.g. through
            // EXTCODEHASH) — the store keeps zero hashes for EOAs.
            let entry = match info {
                Some(info) => DbAccount {
                    info,
                    ..Default::default()
                },
                None => DbAccount::new_not_existing(),
            };
            cache_db.cache.accounts.insert(address, entry);
        }
    }

    fn simulate_zksync(
        &self,
        sim: &mut RevmSimulation<StateOf<C>>,
        txs: &[CallRequest],
        cancel_token: &CancellationToken,
    ) -> RpcResult<(Vec<DebankSingleSimulateResult>, bool)> {
        let block = &sim.block;
        let memory_db = &mut sim.db;
        let mut results: Vec<DebankSingleSimulateResult> = Vec::new();
        let mut success = true;
        let sys_ctx = Address::from_slice(
            super::zksync_era::bootloader::constants::SYSTEM_CONTEXT_ADDRESS.as_bytes(),
        );
        let s271: u64 = memory_db
            .storage_ref(sys_ctx, alloy::primitives::U256::from(271))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(0);
        let gas_per_pubdata_byte = if s271 > 0 {
            s271
        } else {
            super::zksync_era::bootloader::constants::DEFAULT_GAS_PER_PUBDATA
        };

        let s6: u64 = memory_db
            .storage_ref(sys_ctx, alloy::primitives::U256::from(6))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(0);
        let base_fee = if s6 > 0 {
            s6
        } else {
            super::zksync_era::bootloader::constants::DEFAULT_L2_BASE_FEE
        };

        let s273: u64 = memory_db
            .storage_ref(sys_ctx, alloy::primitives::U256::from(273))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(1);
        let settlement_layer = if s273 > 0 { s273 } else { 1 };

        // Determine previous block values for resetting 0x800b slots 9 and 10
        let prev_block_state = if block.header.number > 0 {
            self.0
                .db()
                .state_at(BlockId::Number(BlockNumberOrTag::Number(
                    block.header.number - 1,
                )))
                .ok()
                .flatten()
        } else {
            None
        };

        let (reset_slot9, reset_slot10, sim_block_num, sim_block_ts, prev_block_hash) =
            if let Some(prev_state) = prev_block_state {
                let prev_wrap = self.0.wrap_storage(prev_state);
                let p_slot9 = prev_wrap
                    .storage_ref(sys_ctx, alloy::primitives::U256::from(9))
                    .unwrap_or_default();
                let p_slot10 = prev_wrap
                    .storage_ref(sys_ctx, alloy::primitives::U256::from(10))
                    .unwrap_or_default();

                let p9_bytes = p_slot9.to_be_bytes::<32>();
                let p_num = u128::from_be_bytes(p9_bytes[0..16].try_into().unwrap());
                let p_ts = u128::from_be_bytes(p9_bytes[16..32].try_into().unwrap());

                let p_slot = 11 + (p_num.saturating_sub(1) % 257);
                let p_l2_hash = prev_wrap
                    .storage_ref(sys_ctx, alloy::primitives::U256::from(p_slot))
                    .unwrap_or_default();

                use tiny_keccak::{Hasher, Keccak};
                let mut digest = [0u8; 128];
                primitive_types::U256::from(p_num).to_big_endian(&mut digest[0..32]);
                primitive_types::U256::from(p_ts).to_big_endian(&mut digest[32..64]);
                digest[64..96].copy_from_slice(&p_l2_hash.to_be_bytes::<32>());
                digest[96..128].copy_from_slice(&p_slot10.to_be_bytes::<32>());

                let mut hasher = Keccak::v256();
                hasher.update(&digest);
                let mut expected_hash = [0u8; 32];
                hasher.finalize(&mut expected_hash);

                (
                    p_slot9,
                    p_slot10,
                    block.header.number,
                    block.header.timestamp,
                    primitive_types::H256(expected_hash),
                )
            } else {
                // Fallback if previous block state is not available
                let cur_slot9 = memory_db
                    .storage_ref(sys_ctx, alloy::primitives::U256::from(9))
                    .unwrap_or_default();
                let cur_s9_bytes = cur_slot9.to_be_bytes::<32>();
                let c_num = u128::from_be_bytes(cur_s9_bytes[0..16].try_into().unwrap());
                let c_ts = u128::from_be_bytes(cur_s9_bytes[16..32].try_into().unwrap());

                let (b_num, b_ts, p_hash) = if c_num > 0 {
                    use tiny_keccak::{Hasher, Keccak};
                    let rolling_hash = memory_db
                        .storage_ref(sys_ctx, alloy::primitives::U256::from(10))
                        .unwrap_or_default();
                    let prev_slot = 11 + (c_num.saturating_sub(1) % 257);
                    let prev_l2_hash = memory_db
                        .storage_ref(sys_ctx, alloy::primitives::U256::from(prev_slot))
                        .unwrap_or_default();

                    let mut digest = [0u8; 128];
                    primitive_types::U256::from(c_num).to_big_endian(&mut digest[0..32]);
                    primitive_types::U256::from(c_ts).to_big_endian(&mut digest[32..64]);
                    digest[64..96].copy_from_slice(&prev_l2_hash.to_be_bytes::<32>());
                    digest[96..128].copy_from_slice(&rolling_hash.to_be_bytes::<32>());

                    let mut hasher = Keccak::v256();
                    hasher.update(&digest);
                    let mut expected_hash = [0u8; 32];
                    hasher.finalize(&mut expected_hash);

                    (
                        (c_num + 1) as u64,
                        (c_ts + 1) as u64,
                        primitive_types::H256(expected_hash),
                    )
                } else {
                    (
                        block.header.number,
                        block.header.timestamp,
                        primitive_types::H256::zero(),
                    )
                };
                (
                    cur_slot9,
                    memory_db
                        .storage_ref(sys_ctx, alloy::primitives::U256::from(10))
                        .unwrap_or_default(),
                    b_num,
                    b_ts,
                    p_hash,
                )
            };

        for req in txs {
            if cancel_token.is_cancelled() {
                return Err(internal_rpc_err(
                    "simulate transactions cancelled by caller".to_string(),
                ));
            }

            if let Some(last_res) = results.last() {
                if last_res.code != 0 {
                    results.push(last_res.clone());
                    continue;
                }
            }

            // Reset SystemContext slots 9 and 10 in memory_db
            let _ = memory_db.insert_account_storage(
                sys_ctx,
                alloy::primitives::U256::from(9),
                reset_slot9,
            );
            let _ = memory_db.insert_account_storage(
                sys_ctx,
                alloy::primitives::U256::from(10),
                reset_slot10,
            );

            let caller = req.from.unwrap_or_else(|| Address::repeat_byte(0x11));
            let to = match req.to {
                Some(alloy::primitives::TxKind::Call(addr)) => Some(addr),
                _ => None,
            };
            let data = req.input.clone().into_input().unwrap_or_default();
            let value = req.value.unwrap_or_default();
            let gas_limit = req.gas;
            let nonce = req.nonce;
            let transaction_type = req.transaction_type;
            let max_fee_per_gas = req.max_fee_per_gas;
            let gas_price = req.gas_price;
            let tx_hash = alloy::primitives::B256::random();

            let sim_res = super::zksync_era::simulate_era_transaction(
                &*memory_db,
                caller,
                to,
                &data,
                value,
                gas_limit,
                nonce,
                transaction_type,
                max_fee_per_gas,
                gas_price,
                sim_block_num,
                sim_block_ts,
                prev_block_hash,
                base_fee,
                gas_per_pubdata_byte,
                settlement_layer,
                tx_hash,
                cancel_token.clone(),
            );

            match sim_res {
                Ok(out) => {
                    if out.single_result.code != 0 {
                        success = false;
                    } else {
                        // Apply storage changes to memory_db for subsequent transactions
                        for ((contract, key), val) in out.storage_changes {
                            let c_addr = Address::from_slice(contract.as_bytes());
                            let mut k_b = [0u8; 32];
                            key.to_big_endian(&mut k_b);
                            let k_u256 = alloy::primitives::U256::from_be_bytes(k_b);
                            let mut v_b = [0u8; 32];
                            val.to_big_endian(&mut v_b);
                            let v_u256 = alloy::primitives::U256::from_be_bytes(v_b);
                            let _ = memory_db.insert_account_storage(c_addr, k_u256, v_u256);
                        }
                    }
                    results.push(out.single_result);
                }
                Err(e) => {
                    success = false;
                    results.push(DebankSingleSimulateResult {
                        code: 1000,
                        err: format!("Simulation error: {e}"),
                        error_traces: Some(Vec::new()),
                        error_events: Some(Vec::new()),
                        ..Default::default()
                    });
                }
            }
        }

        Ok((results, success))
    }
}

impl<C> ExecEngine for RevmEngine<C>
where
    C: ApiCore,
    C::DB: EvmStorageRead,
    C::TransactionError: ToJsonRpcError + GetTransactionError,
    C::EvmHaltReason: Debug + Clone + GetHaltReason,
    DebankErrorCode: From<C::EvmHaltReason>,
    PreErrorCode: From<C::EvmHaltReason>,
{
    type CallState = RevmCalls<StateOf<C>>;
    type SimState = RevmSimulation<StateOf<C>>;

    fn virtual_balance(&self) -> Option<U256> {
        self.0.virtual_balance()
    }

    fn open_calls(
        &self,
        state: StateOf<C>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
        state_override: Option<StateOverride>,
        cache: CallCache,
        prefetch: Option<(&[CallRequest], &CancellationToken)>,
    ) -> RpcResult<Self::CallState> {
        let mut block_env = block_env_from_block(block);
        let wrapped = self.0.wrap_storage(state);
        let db = if cache == CallCache::Plain {
            RevmCallDb::Plain(wrapped)
        } else {
            let mut cache_db = CacheDB::new(wrapped);
            if let Some(overrides) = block_overrides {
                utils::apply_block_overrides(
                    overrides,
                    &mut cache_db,
                    &mut block_env,
                    block.header.clone(),
                );
            }
            if let Some(state_override) = state_override {
                utils::apply_state_overrides(state_override, &mut cache_db)?;
            }
            // Prefetch only on backends that opt in: archive supports explicit
            // batches but keeps eager prefetch off pending workload measurements;
            // MDBX and OVM account reads are scalar. Under fast_fail an early
            // failure can waste eager reads, so the prefetch window is capped.
            if let Some((requests, cancel_token)) = prefetch {
                if cache_db.db.supports_batched_reads() {
                    Self::prefetch_multi_call_accounts(requests, &mut cache_db, cancel_token);
                }
            }
            match cache {
                CallCache::Overlay => RevmCallDb::Overlay(cache_db),
                _ => RevmCallDb::Request(cache_db),
            }
        };
        Ok(RevmCalls {
            block: block.clone(),
            block_env,
            db,
        })
    }

    fn with_calls<R>(&self, calls: Self::CallState, f: impl FnOnce(&mut CallRunner<'_>) -> R) -> R {
        let RevmCalls {
            block,
            block_env,
            db,
        } = calls;
        match db {
            RevmCallDb::Plain(state) => {
                f(&mut |request| self.call_on(&block, &block_env, state.clone(), request))
            }
            RevmCallDb::Overlay(db) => {
                f(&mut |request| self.call_on(&block, &block_env, &db, request))
            }
            RevmCallDb::Request(db) => {
                let db = utils::RequestCacheDB::new(db);
                self.0.with_call_executor(&block_env, &db, |exec| {
                    f(&mut |request| {
                        let tx = self
                            .0
                            .create_txn_env(
                                &block,
                                &block_env,
                                request,
                                &db,
                                self.0.evm_cfg().cfg.chain_id,
                            )
                            .map_err(ExecError::request)?;
                        exec(tx).map(outcome).map_err(exec_error)
                    })
                })
            }
        }
    }

    fn open_simulation(
        &self,
        state: StateOf<C>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<Self::SimState> {
        let mut block_env = block_env_from_block(block);
        let mut memory_db = CacheDB::new(self.0.wrap_storage(state));
        if let Some(overrides) = block_overrides {
            let header = utils::apply_block_overrides(
                overrides,
                &mut memory_db,
                &mut block_env,
                block.header.clone(),
            );
            if let Some(header) = header {
                self.0
                    .apply_pre_execution_changes(header, &block_env, &mut memory_db)?;
            }
        }
        Ok(RevmSimulation {
            block: block.clone(),
            block_env,
            db: memory_db,
        })
    }

    fn simulate(
        &self,
        sim: &mut Self::SimState,
        request: CallRequest,
        replay_index: Option<u64>,
        trace: TraceRequest,
    ) -> RpcResult<(ExecOutcome, TraceOutput)> {
        let mut tx = self.0.create_txn_env(
            &sim.block,
            &sim.block_env,
            request,
            &sim.db,
            self.0.evm_cfg().cfg.chain_id,
        )?;
        if let Some(index) = replay_index {
            tx.set_stateful_simulation_context(sim.block.header.hash, index);
        }
        match trace {
            TraceRequest::Debank { tx_hash } => {
                let mut trace_cfg = TracingInspectorConfig::default_parity()
                    .set_record_logs(true)
                    .set_steps(true);
                trace_cfg.record_opcodes_filter = Some(OpcodeFilter::new().enabled(OpCode::SSTORE));
                let (res, (traces, events)) = self
                    .0
                    .inspect_tx_commit(
                        &sim.block_env,
                        &mut sim.db,
                        trace_cfg,
                        |inspector| build_debank_traces(tx_hash, inspector.into_traces()),
                        tx,
                    )
                    .map_err(|e| e.to_rpc_error())?;
                Ok((outcome(res), TraceOutput::Debank(traces, events)))
            }
            TraceRequest::Parity(tx_info) => {
                let (res, traces) = self
                    .0
                    .inspect_tx_commit(
                        &sim.block_env,
                        &mut sim.db,
                        TracingInspectorConfig::default_parity(),
                        |inspector| {
                            inspector
                                .into_parity_builder()
                                .into_localized_transaction_traces(tx_info)
                        },
                        tx,
                    )
                    .map_err(|e| e.to_rpc_error())?;
                Ok((outcome(res), TraceOutput::Parity(traces)))
            }
            TraceRequest::Geth => {
                // Use geth config to enable step recording for struct logs
                let (res, inspector) = self
                    .0
                    .inspect_tx_commit(
                        &sim.block_env,
                        &mut sim.db,
                        TracingInspectorConfig::default_geth(),
                        |inspector| inspector,
                        tx,
                    )
                    .map_err(|e| e.to_rpc_error())?;
                let (gas_used, return_value) = match &res {
                    ExecutionResult::Success { gas, output, .. } => {
                        (gas.tx_gas_used(), output.data().clone())
                    }
                    ExecutionResult::Revert { gas, output, .. } => {
                        (gas.tx_gas_used(), output.clone())
                    }
                    ExecutionResult::Halt { gas, .. } => {
                        (gas.tx_gas_used(), alloy::primitives::Bytes::new())
                    }
                };
                let frame = inspector.into_geth_builder().geth_traces(
                    gas_used,
                    return_value,
                    GethDefaultTracingOptions::default(),
                );
                Ok((outcome(res), TraceOutput::Geth(frame)))
            }
        }
    }

    fn simulate_natively(
        &self,
        sim: &mut Self::SimState,
        requests: &[CallRequest],
        cancel_token: &CancellationToken,
    ) -> Option<RpcResult<(Vec<DebankSingleSimulateResult>, bool)>> {
        if !self.0.evm_cfg().zksync {
            return None;
        }
        Some(self.simulate_zksync(sim, requests, cancel_token))
    }

    fn estimate(
        &self,
        state: StateOf<C>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
        request: CallRequest,
        cancel_token: CancellationToken,
        search: impl FnOnce(&mut dyn Estimator) -> RpcResult<U256>,
    ) -> RpcResult<U256> {
        let mut block_env = block_env_from_block(block);
        let mut cache_db = CacheDB::new(self.0.wrap_storage(state));
        if let Some(overrides) = block_overrides {
            utils::apply_block_overrides(
                overrides,
                &mut cache_db,
                &mut block_env,
                block.header.clone(),
            );
        }
        // The binary search re-executes the same tx many times; the
        // request-scoped cache lets every retry after the first read its
        // state from memory instead of re-walking the layered state.
        let memory_db = utils::RequestCacheDB::new(cache_db);

        if self.0.evm_cfg().zksync {
            let caller = request.from.unwrap_or_else(|| Address::repeat_byte(0x11));
            let to = match request.to {
                Some(alloy::primitives::TxKind::Call(addr)) => Some(addr),
                _ => None,
            };
            let data = request.input.clone().into_input().unwrap_or_default();
            let value = request.value.unwrap_or_default();
            let block_number = block_env.number.to();
            let block_timestamp = block_env.timestamp.to();
            let base_fee = block_env.basefee;
            let gas_per_pubdata_byte = 0;
            let block_hash = block.header.hash;

            let gas = crate::api_impl::zksync_era::estimate_era_gas(
                &memory_db,
                caller,
                to,
                &data,
                value,
                block_number,
                block_timestamp,
                Some(block_hash),
                base_fee,
                gas_per_pubdata_byte,
                cancel_token,
            )
            .map_err(|e| rpc_error_with_code(DebankErrorCode::EvmFailed as i32, e))?;

            return Ok(U256::from(gas));
        }

        let cfg = &self.0.evm_cfg().cfg;
        // Keep the configured RPC cap separate from the chain's consensus cap.
        // Cfg::tx_gas_limit_cap() cannot be used here because it derives the
        // Ethereum EIP-7825 cap from Osaka when the raw field is None; Arbitrum
        // is explicitly exempt and enforces its state-derived limit in its handler.
        let chain_spec: EthSpecId = cfg.spec().clone().into();
        let consensus_cap = self.0.consensus_tx_gas_limit_cap(chain_spec, &block_env);
        let max_gas_limit =
            estimate_gas_limit_cap(cfg.tx_gas_limit_cap, consensus_cap, block_env.gas_limit);
        let mut tx = self.0.create_txn_env(
            block,
            &block_env,
            request.clone(),
            &memory_db,
            self.0.evm_cfg().cfg.chain_id,
        )?;
        tx.set_gas_estimation();
        search(&mut RevmEstimator {
            engine: &self.0,
            block,
            block_env: &block_env,
            db: &memory_db,
            request,
            tx,
            max_gas_limit,
        })
    }
}

struct RevmEstimator<'a, C: ApiCore, DB> {
    engine: &'a C,
    block: &'a BlockInfo,
    block_env: &'a BlockEnv,
    db: &'a DB,
    request: CallRequest,
    /// Keeps the gas limit it was built with; runs use a copy.
    tx: <C as EvmExecutor>::Tx,
    max_gas_limit: u64,
}

impl<C, DB> Estimator for RevmEstimator<'_, C, DB>
where
    C: ApiCore,
    C::EvmHaltReason: Debug + Clone + GetHaltReason,
    C::TransactionError: ToJsonRpcError + GetTransactionError,
    DebankErrorCode: From<C::EvmHaltReason>,
    PreErrorCode: From<C::EvmHaltReason>,
    DB: DatabaseRef + Debug,
    DB::Error: Sync + Send + 'static,
{
    fn gas_limit(&self) -> u64 {
        self.tx.gas_limit()
    }

    fn max_gas_limit(&self) -> u64 {
        self.max_gas_limit
    }

    fn is_transfer_to_no_code(&self) -> bool {
        // Skipped with a virtual balance (Tempo): its TIP-1000 nonce==0
        // surcharge adds 250k gas that the base cost doesn't account for.
        if GasFeeHandler::virtual_balance(self.engine).is_some() || !self.tx.input().is_empty() {
            return false;
        }
        let TransactTo::Call(to) = self.tx.kind() else {
            return false;
        };
        let Ok(account) = self.db.basic_ref(to) else {
            return false;
        };
        account
            .map(|account| account.is_empty_code_hash() || account.code_hash().is_zero())
            .unwrap_or(true)
    }

    fn gas_allowance(&self) -> RpcResult<Option<u64>> {
        if self.tx.gas_price() == 0 {
            return Ok(None);
        }
        self.engine
            .gas_allowance(&self.request, &self.tx, self.db, self.block_env)
            .map(Some)
    }

    fn run(&mut self, gas_limit: u64) -> Result<ExecOutcome, ExecError> {
        let mut tx = self.tx.clone();
        tx.set_gas_limit(gas_limit);
        self.engine
            .transact_for_estimation(self.block_env, self.db, tx)
            .map(outcome)
            .map_err(exec_error)
    }

    fn l1_overhead(&self, gas_limit: u64) -> u64 {
        let mut tx = self.tx.clone();
        tx.set_gas_limit(gas_limit);
        self.engine
            .estimate_l1_overhead(self.block, self.block_env, tx, self.db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::sol_types::SolError;
    use leafage_evm_types::{
        DebankSingleCallResult, DebankSingleSimulateResult as Sim, PreResult, SingleCallResult,
    };
    use revm::context::result::{OutOfGasError, Output, ResultGas, SuccessReason};

    fn results() -> Vec<ExecutionResult<HaltReason>> {
        let gas = ResultGas::default()
            .with_total_gas_spent(50_000)
            .with_refunded(4_000);
        let log = alloy::primitives::Log::new_unchecked(
            Address::repeat_byte(0xaa),
            vec![H256::repeat_byte(1)],
            alloy::primitives::Bytes::from_static(b"x"),
        );
        vec![
            ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas,
                logs: vec![log.clone(), log],
                output: Output::Call(alloy::primitives::Bytes::from_static(&[1, 2])),
            },
            ExecutionResult::Success {
                reason: SuccessReason::Return,
                gas,
                logs: vec![],
                output: Output::Create(
                    alloy::primitives::Bytes::from_static(&[3]),
                    Some(Address::repeat_byte(2)),
                ),
            },
            ExecutionResult::Revert {
                gas,
                logs: vec![],
                // Error(string) "boom"
                output: alloy::sol_types::Revert::from("boom").abi_encode().into(),
            },
            ExecutionResult::Revert {
                gas,
                logs: vec![],
                output: alloy::primitives::Bytes::from_static(&[0x55, 0x6f]),
            },
            ExecutionResult::Halt {
                reason: HaltReason::OutOfGas(OutOfGasError::Memory),
                gas,
                logs: vec![],
            },
            ExecutionResult::Halt {
                reason: HaltReason::OutOfFunds,
                gas,
                logs: vec![],
            },
            ExecutionResult::Halt {
                reason: HaltReason::NonceOverflow,
                gas,
                logs: vec![],
            },
        ]
    }

    fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
        serde_json::to_value(value).unwrap()
    }

    /// Every RPC result built from an [`ExecOutcome`] equals the one the
    /// RPCs built from the revm result before the engine split.
    #[test]
    fn outcome_conversions_match_revm_results() {
        for result in results() {
            let o = outcome(result.clone());
            let a: DebankSingleCallResult = result.clone().into();
            assert_eq!(json(&o.clone().into_debank_call()), json(&a));
            let a: SingleCallResult = result.clone().into();
            assert_eq!(json(&o.clone().into_multi_call()), json(&a));
            let a: Sim = result.clone().into();
            assert_eq!(json(&o.clone().into_debank_simulate()), json(&a));
            let a: PreResult = result.clone().into();
            assert_eq!(json(&o.clone().into_pre()), json(&a));
        }
    }

    #[test]
    fn halts_keep_the_estimate_handling() {
        assert_eq!(
            halt_info(&HaltReason::OutOfGas(OutOfGasError::Basic)).estimate,
            EstimateHalt::RaiseLow
        );
        assert_eq!(
            halt_info(&HaltReason::InvalidFEOpcode).estimate,
            EstimateHalt::RaiseLow
        );
        assert_eq!(
            halt_info(&HaltReason::OutOfFunds).estimate,
            EstimateHalt::Fail {
                code: DebankErrorCode::BalanceExhausted as i32,
                message: "Halted: OutOfFunds".to_string(),
            }
        );
    }
}
