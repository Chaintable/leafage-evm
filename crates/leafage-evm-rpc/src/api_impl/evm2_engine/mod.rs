//! [`ExecEngine`] on evm2. A chain implements [`Evm2Chain`].

mod convert;
pub(crate) mod db;
#[cfg(test)]
mod tests;

use crate::api_impl::core::{ApiBase, EvmCfg};
use crate::api_impl::debank::estimate_gas_limit_cap;
use crate::api_impl::engine::{
    CallCache, CallRunner, Estimator, ExecEngine, ExecError, ExecOutcome, StateOf, TraceOutput,
    TraceRequest,
};
use crate::api_impl::token_collector::TokenCollector;
use crate::api_impl::utils::override_block_env;
use crate::error::rpc_error_with_code;
use alloy::consensus::transaction::Recovered;
use alloy::consensus::Transaction as _;
use alloy::eips::eip2718::Typed2718;
use alloy::rpc::types::trace::geth::GethDefaultTracingOptions;
use db::{Evm2Db, Store};
use evm2::config::ExecutionConfig;
use evm2::env::{BlockEnv, BlockEnvExt};
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerError, TxRegistry};
use evm2::{AccountInfo, EvmFeatures, EvmTypes, EvmTypesHost, OpcodeSet, TxResult, Version};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use jsonrpsee::http_client::HttpClient;
use leafage_evm_storage::{EvmStorageRead, StateDB};
use leafage_evm_types::{
    block_env_from_block, BlockInfo, BlockOverrides, CallRequest, DebankBlock, DebankErrorCode,
    DebankSingleSimulateResult, Header, StateOverride, U256,
};
use revm::context::CfgEnv;
use revm::primitives::eip7825;
use revm::primitives::hardfork::SpecId as EthSpecId;
use std::fmt::Debug;
use std::ops::Deref;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub(crate) type Evm<C> = evm2::Evm<'static, <C as Evm2Chain>::Types>;
type Tx<C> = <<C as Evm2Chain>::Types as EvmTypesHost>::Tx;
type Spec<C> = <<C as Evm2Chain>::Types as EvmTypesHost>::SpecId;

/// What a chain supplies to run on evm2.
pub(crate) trait Evm2Chain: ApiBase<DB: EvmStorageRead> {
    /// The chain's evm2 types: transaction, spec and extension data.
    type Types: EvmTypes<
        Tx: Typed2718 + alloy::consensus::Transaction + Clone,
        EvmExt: Default,
        BlockEnvExt: Default,
    >;

    /// The rules for a block: its spec, and the execution config holding
    /// the feature flags and the instruction table.
    fn evm_config(&self, block_env: &BlockEnv<Self::Types>) -> (Spec<Self>, ExecutionConfig<Self::Types>);

    /// The handlers of the transaction types the chain accepts.
    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>>;

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>>;

    /// The block env of `block`, after the block overrides.
    fn block_env(&self, _block: &BlockInfo, env: BlockEnvExt) -> BlockEnv<Self::Types> {
        env.with_ext(Default::default())
    }

    /// Converts an account read from storage; chains that keep data in
    /// the account extension fill it here.
    fn read_account(info: revm::state::AccountInfo) -> AccountInfo {
        db::account_info(info)
    }

    /// The system changes a block with a new number makes before its
    /// transactions, for simulations that override the block number.
    fn apply_pre_execution_changes(&self, _header: &Header, _evm: &mut Evm<Self>) -> RpcResult<()> {
        Ok(())
    }

    /// The transaction for `request`. `replay_index` is its position in a
    /// simulated batch.
    fn build_tx(
        &self,
        block: &BlockInfo,
        evm: &mut Evm<Self>,
        request: CallRequest,
        replay_index: Option<u64>,
    ) -> RpcResult<Recovered<Tx<Self>>>;

    fn set_gas_limit(tx: &mut Tx<Self>, gas_limit: u64);

    /// Converts a chain error carried in `HandlerError::External`.
    fn external_error(&self, err: &HandlerError) -> ExecError {
        ExecError {
            rpc: rpc_error_with_code(DebankErrorCode::EvmFailed as i32, err.to_string()),
            call_scoped: true,
            estimate: None,
        }
    }

    /// The per-transaction gas cap of the consensus rules.
    fn consensus_tx_gas_limit_cap(&self, spec: Spec<Self>, _block_env: &BlockEnv<Self::Types>) -> u64 {
        if spec.into() >= evm2::SpecId::OSAKA {
            eip7825::TX_GAS_LIMIT_CAP
        } else {
            u64::MAX
        }
    }

    /// The balance every account reports, on chains without a native token.
    fn virtual_balance(&self) -> Option<U256> {
        None
    }

    /// The highest gas limit the sender can pay for.
    fn gas_allowance(
        &self,
        request: &CallRequest,
        tx: &Recovered<Tx<Self>>,
        evm: &mut Evm<Self>,
    ) -> RpcResult<u64> {
        let balance = evm
            .read_account_info(&tx.signer())
            .map_err(|e| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, e.to_string())
            })?
            .map(|account| account.balance)
            .unwrap_or_default()
            .checked_sub(tx.value())
            .ok_or_else(|| {
                rpc_error_with_code(
                    DebankErrorCode::BalanceExhausted as i32,
                    "Insufficient funds".to_string(),
                )
            })?;
        let fee_cap = request_fee_cap(request, evm.block().basefee);
        Ok(balance
            .checked_div(U256::from(fee_cap))
            .unwrap_or_default()
            .saturating_to::<u64>())
    }

    /// Gas charged outside execution, such as an L1 data fee.
    fn l1_overhead(&self, _block: &BlockInfo, _tx: &Recovered<Tx<Self>>, _evm: &mut Evm<Self>) -> u64 {
        0
    }
}

/// The fee cap a request asks for, as revm's transaction carries it: the
/// legacy gas price, or the 1559 max fee defaulting to the base fee.
pub(crate) fn request_fee_cap(request: &CallRequest, basefee: U256) -> u128 {
    match (request.gas_price, request.max_fee_per_gas, request.max_priority_fee_per_gas) {
        (Some(gas_price), None, None) => gas_price,
        (None, None, None) => 0,
        (_, max_fee, _) => max_fee.unwrap_or(basefee.saturating_to()),
    }
}

/// The evm2 spec of a revm spec; both list the same forks.
pub(crate) fn spec_id(spec: EthSpecId) -> evm2::SpecId {
    use evm2::SpecId as S;
    match spec {
        EthSpecId::FRONTIER => S::FRONTIER,
        EthSpecId::HOMESTEAD => S::HOMESTEAD,
        EthSpecId::TANGERINE => S::TANGERINE,
        EthSpecId::SPURIOUS_DRAGON => S::SPURIOUS_DRAGON,
        EthSpecId::BYZANTIUM => S::BYZANTIUM,
        EthSpecId::PETERSBURG => S::PETERSBURG,
        EthSpecId::ISTANBUL => S::ISTANBUL,
        EthSpecId::BERLIN => S::BERLIN,
        EthSpecId::LONDON => S::LONDON,
        EthSpecId::MERGE => S::MERGE,
        EthSpecId::SHANGHAI => S::SHANGHAI,
        EthSpecId::CANCUN => S::CANCUN,
        EthSpecId::PRAGUE => S::PRAGUE,
        EthSpecId::OSAKA => S::OSAKA,
        EthSpecId::AMSTERDAM => S::AMSTERDAM,
    }
}

/// The evm2 version with the checks a revm config turns off, turned off.
pub(crate) fn version_from_cfg<S: Into<EthSpecId> + Clone>(cfg: &CfgEnv<S>) -> Version {
    let spec: EthSpecId = cfg.spec.clone().into();
    let mut version = Version::new(spec_id(spec));
    let off = [
        (cfg.disable_nonce_check, EvmFeatures::NONCE_CHECK),
        (cfg.disable_balance_check, EvmFeatures::BALANCE_CHECK),
        (cfg.disable_block_gas_limit, EvmFeatures::BLOCK_GAS_LIMIT_CHECK),
        (cfg.disable_eip3607, EvmFeatures::EIP3607),
        (cfg.disable_base_fee, EvmFeatures::BASE_FEE_CHECK),
        (cfg.disable_eip3541, EvmFeatures::EIP3541),
        (cfg.disable_eip7623, EvmFeatures::EIP7623),
        // revm does not top up balances when it charges no fee.
        (cfg.disable_fee_charge, EvmFeatures::FEE_CHARGE | EvmFeatures::BALANCE_TOP_UP),
        (!cfg.tx_chain_id_check, EvmFeatures::TX_CHAIN_ID_CHECK),
    ];
    for (disabled, feature) in off {
        if disabled {
            version.features.remove(feature);
        }
    }
    version.chain_id = cfg.chain_id;
    version.tx_gas_limit_cap = match cfg.tx_gas_limit_cap {
        Some(0) => u64::MAX,
        Some(cap) => cap,
        None if spec.is_enabled_in(EthSpecId::OSAKA) => eip7825::TX_GAS_LIMIT_CAP,
        None => u64::MAX,
    };
    // revm has no per-frame memory limit.
    version.memory_limit = u32::MAX as u64;
    version
}

/// Runs a chain's evm2 implementation behind [`ExecEngine`].
pub(crate) struct Evm2Engine<C>(pub(crate) C);

impl<C> Deref for Evm2Engine<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.0
    }
}

impl<C: ApiBase> ApiBase for Evm2Engine<C> {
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

/// The request state every call or simulated transaction starts from.
pub(crate) struct Evm2State<C: Evm2Chain> {
    block: Arc<BlockInfo>,
    block_env: BlockEnv<C::Types>,
    db: Evm2Db<StateOf<C>>,
}

impl<C: Evm2Chain> Clone for Evm2State<C> {
    fn clone(&self) -> Self {
        Self {
            block: self.block.clone(),
            block_env: self.block_env.clone(),
            db: self.db.clone(),
        }
    }
}

pub(crate) struct Evm2Simulation<C: Evm2Chain> {
    block: Arc<BlockInfo>,
    evm: Evm<C>,
}

impl<C: Evm2Chain> Evm2Engine<C>
where
    StateOf<C>: StateDB + Debug,
{
    /// Builds the block env and the database with the overrides. Returns
    /// the header for the pre-execution changes when the block number moves.
    fn open(
        &self,
        state: StateOf<C>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
    ) -> (Evm2State<C>, Option<Header>) {
        let mut env = block_env_from_block(block);
        let mut db = db::new_db(Store::new(self.0.wrap_storage(state), C::read_account));
        let mut header = None;
        if let Some(overrides) = block_overrides {
            let (new_header, block_hashes) =
                override_block_env(overrides, &mut env, block.header.clone());
            header = new_header;
            for (number, hash) in block_hashes.into_iter().flatten() {
                db.insert_block_hash(&U256::from(number), &hash);
            }
        }
        let block_env = BlockEnvExt::<()> {
            number: U256::from(env.number),
            beneficiary: env.beneficiary,
            timestamp: env.timestamp,
            gas_limit: U256::from(env.gas_limit),
            basefee: U256::from(env.basefee),
            difficulty: env.difficulty,
            prevrandao: env.prevrandao.map(Into::into).unwrap_or_default(),
            blob_basefee: U256::from(revm::context::Block::blob_gasprice(&env).unwrap_or(1)),
            ..Default::default()
        };
        let block_env = self.0.block_env(block, block_env);
        (
            Evm2State {
                block: block.clone(),
                block_env,
                db,
            },
            header,
        )
    }

    fn new_evm(&self, state: Evm2State<C>) -> (Arc<BlockInfo>, Evm<C>) {
        let (spec, config) = self.0.evm_config(&state.block_env);
        let evm = evm2::Evm::new_with_execution_config(
            config,
            spec,
            state.block_env,
            self.0.tx_registry(spec),
            state.db,
            self.0.precompiles(spec),
        );
        (state.block, evm)
    }

    fn exec_error(&self, err: HandlerError) -> ExecError {
        convert::handler_error(err, |err| self.0.external_error(err))
    }

    fn call(
        &self,
        block: &BlockInfo,
        evm: &mut Evm<C>,
        request: CallRequest,
    ) -> Result<ExecOutcome, ExecError> {
        let tx = self
            .0
            .build_tx(block, evm, request, None)
            .map_err(ExecError::request)?;
        let result = evm.call_tx(&tx).map_err(|e| self.exec_error(e))?;
        convert::outcome(result)
    }
}

impl<C: Evm2Chain> ExecEngine for Evm2Engine<C>
where
    StateOf<C>: StateDB + Debug,
    Evm2State<C>: Send,
{
    type CallState = Evm2State<C>;
    type SimState = Evm2Simulation<C>;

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
        // Every call of a run shares one EVM and its read cache, so the
        // cache kinds only differ in which overrides they take.
        let (mut state, _) = if cache == CallCache::Plain {
            self.open(state, block, None)
        } else {
            self.open(state, block, block_overrides)
        };
        if cache != CallCache::Plain {
            if let Some(state_override) = state_override {
                db::apply_state_overrides(state_override, &mut state.db)?;
            }
        }
        if let Some((requests, cancel_token)) = prefetch {
            db::prefetch_accounts(requests, &mut state.db, cancel_token);
        }
        Ok(state)
    }

    fn with_calls<R>(&self, calls: Self::CallState, f: impl FnOnce(&mut CallRunner<'_>) -> R) -> R {
        let (block, mut evm) = self.new_evm(calls);
        f(&mut |request| self.call(&block, &mut evm, request))
    }

    fn open_simulation(
        &self,
        state: StateOf<C>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<Self::SimState> {
        let (state, header) = self.open(state, block, block_overrides);
        let (block, mut evm) = self.new_evm(state);
        if let Some(header) = header {
            self.0.apply_pre_execution_changes(&header, &mut evm)?;
        }
        Ok(Evm2Simulation { block, evm })
    }

    fn simulate(
        &self,
        sim: &mut Self::SimState,
        request: CallRequest,
        replay_index: Option<u64>,
        trace: TraceRequest,
    ) -> RpcResult<(ExecOutcome, TraceOutput)> {
        let tx = self
            .0
            .build_tx(&sim.block, &mut sim.evm, request, replay_index)?;
        let config = match &trace {
            TraceRequest::Debank { .. } => {
                let mut config = TracingInspectorConfig::default_parity()
                    .set_record_logs(true)
                    .set_steps(true);
                config.record_opcodes_filter = Some(OpcodeSet::from_iter([0x55]));
                config
            }
            TraceRequest::Parity(_) => TracingInspectorConfig::default_parity(),
            TraceRequest::Geth => TracingInspectorConfig::default_geth(),
        };
        let mut inspector = TracingInspector::new(config);
        let result = sim
            .evm
            .transact_with_inspector(&tx, &mut inspector)
            .map_err(|e| self.exec_error(e).rpc)?
            .commit();
        let output = match trace {
            TraceRequest::Debank { tx_hash } => {
                let (traces, events) =
                    convert::build_debank_traces(tx_hash, inspector.into_traces());
                TraceOutput::Debank(traces, events)
            }
            TraceRequest::Parity(tx_info) => TraceOutput::Parity(
                inspector
                    .into_parity_builder()
                    .into_localized_transaction_traces(tx_info),
            ),
            TraceRequest::Geth => {
                let failed = !result.is_success();
                let return_value = if result.is_halt() {
                    Default::default()
                } else {
                    result.output.clone()
                };
                let mut frame = inspector.into_geth_builder().geth_traces(
                    result.tx_gas_used(),
                    failed,
                    return_value,
                    GethDefaultTracingOptions::default(),
                );
                // revm-inspectors reports a zero refund; evm2-inspectors omits it.
                for log in &mut frame.struct_logs {
                    log.refund_counter.get_or_insert(0);
                }
                TraceOutput::Geth(frame)
            }
        };
        let outcome = convert::outcome(result).map_err(|e| e.rpc)?;
        Ok((outcome, output))
    }

    fn simulate_natively(
        &self,
        _sim: &mut Self::SimState,
        _requests: &[CallRequest],
        _cancel_token: &CancellationToken,
    ) -> Option<RpcResult<(Vec<DebankSingleSimulateResult>, bool)>> {
        None
    }

    fn estimate(
        &self,
        state: StateOf<C>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
        request: CallRequest,
        _cancel_token: CancellationToken,
        search: impl FnOnce(&mut dyn Estimator) -> RpcResult<U256>,
    ) -> RpcResult<U256> {
        let (state, _) = self.open(state, block, block_overrides);
        let (spec, _) = self.0.evm_config(&state.block_env);
        let consensus_cap = self.0.consensus_tx_gas_limit_cap(spec, &state.block_env);
        let block_gas_limit = state.block_env.gas_limit.saturating_to();
        let max_gas_limit = estimate_gas_limit_cap(
            self.0.evm_cfg().cfg.tx_gas_limit_cap,
            consensus_cap,
            block_gas_limit,
        );
        let (block, mut evm) = self.new_evm(state);
        let tx = self.0.build_tx(&block, &mut evm, request.clone(), None)?;
        search(&mut Evm2Estimator {
            engine: self,
            block: &block,
            evm,
            request,
            tx,
            max_gas_limit,
        })
    }
}

struct Evm2Estimator<'a, C: Evm2Chain> {
    engine: &'a Evm2Engine<C>,
    block: &'a BlockInfo,
    evm: Evm<C>,
    request: CallRequest,
    /// Keeps the gas limit it was built with; runs use a copy.
    tx: Recovered<Tx<C>>,
    max_gas_limit: u64,
}

impl<C: Evm2Chain> Evm2Estimator<'_, C> {
    fn with_gas_limit(&self, gas_limit: u64) -> Recovered<Tx<C>> {
        let mut tx = self.tx.clone();
        C::set_gas_limit(tx.inner_mut(), gas_limit);
        tx
    }
}

impl<C: Evm2Chain> Estimator for Evm2Estimator<'_, C>
where
    StateOf<C>: StateDB + Debug,
{
    fn gas_limit(&self) -> u64 {
        self.tx.gas_limit()
    }

    fn max_gas_limit(&self) -> u64 {
        self.max_gas_limit
    }

    fn is_transfer_to_no_code(&mut self) -> bool {
        if self.engine.0.virtual_balance().is_some() || !self.tx.input().is_empty() {
            return false;
        }
        let Some(to) = self.tx.to() else {
            return false;
        };
        match self.evm.read_account_info(&to) {
            Ok(account) => account
                .map(|account| account.is_empty_code_hash() || account.code_hash.is_zero())
                .unwrap_or(true),
            Err(_) => false,
        }
    }

    fn gas_allowance(&mut self) -> RpcResult<Option<u64>> {
        if self.request_fee_cap() == 0 {
            return Ok(None);
        }
        self.engine
            .0
            .gas_allowance(&self.request, &self.tx, &mut self.evm)
            .map(Some)
    }

    fn run(&mut self, gas_limit: u64) -> Result<ExecOutcome, ExecError> {
        let tx = self.with_gas_limit(gas_limit);
        let result = self
            .evm
            .call_tx(&tx)
            .map_err(|e| self.engine.exec_error(e))?;
        convert::outcome(result)
    }

    fn l1_overhead(&mut self, gas_limit: u64) -> u64 {
        let tx = self.with_gas_limit(gas_limit);
        self.engine.0.l1_overhead(self.block, &tx, &mut self.evm)
    }
}

impl<C: Evm2Chain> Evm2Estimator<'_, C> {
    fn request_fee_cap(&self) -> u128 {
        request_fee_cap(&self.request, self.evm.block().basefee)
    }
}
