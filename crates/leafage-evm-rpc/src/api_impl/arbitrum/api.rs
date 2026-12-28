//! Arbitrum Orbit (Nitro) RPC impl.
//!
//! Transaction environment creation reuses mainnet's `create_mainnet_txn_env`
//! because Nitro's normal L2 execution is an Ethereum EVM transaction. Execution
//! uses an Arbitrum-specific EVM builder so ArbOS precompile addresses are
//! available in `eth_call` / gas simulation. The pre-execution hook stays at its
//! no-op default even on Prague: Arbitrum skips the EIP-2935 parent-blockhash
//! system call (go-ethereum-arb gates it on `!IsArbitrum`; block hashes come
//! from the per-block internal tx instead). Nitro's L1 data-posting cost is
//! charged by the Arbitrum EVM handler so RPC gas estimation does not add a
//! second `estimate_l1_overhead`.

use crate::api_impl::arbitrum::evm::create_arbitrum_evm_from_state;
use crate::api_impl::arbitrum::node_interface::{
    configured_legacy_zero_base_fee_until, header_l1_and_arbos_version, NodeInterfaceAction,
};
use crate::api_impl::core::{ApiCore, CallExecutor, EvmExecutor, GasFeeHandler, TxSetter};
use crate::api_impl::mainnet::evm::create_mainnet_txn_env;
use crate::api_impl::ApiImpl;
use crate::error::rpc_error_with_code;
use alloy::primitives::{Bytes, Log, B256, U256, U64};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::arbitrum::arbos_state::ArbStateReader;
use leafage_evm_chains::arbitrum::config::ClassicBuiltinUpgrades;
use leafage_evm_chains::arbitrum::evm::ArbitrumExecutionContext;
use leafage_evm_chains::arbitrum::precompile::ArbitrumPrecompileEnv;
use leafage_evm_chains::arbitrum::tx::{ArbitrumRetryTx, ArbitrumTxContext, ArbitrumTxEnv};
use leafage_evm_chains::arbitrum::{ArbitrumEvmConfig, ArbitrumExecutionMode, ArbitrumHardfork};
use leafage_evm_storage::BlockIndex;
use leafage_evm_types::{BlockEnv, BlockInfo, CallRequest, CfgEnv, DebankErrorCode};
use revm::context::result::{EVMError, ExecutionResult, HaltReason, InvalidTransaction, Output};
use revm::context::ContextTr;
use revm::context::Transaction as _;
use revm::database::CacheDB;
use revm::inspector::NoOpInspector;
use revm::interpreter::InstructionResult;
use revm::primitives::{Address, TxKind};
use revm::{DatabaseCommit, DatabaseRef, ExecuteCommitEvm, InspectCommitEvm};
use revm_inspectors::tracing::types::{CallKind, CallLog, CallTrace, TraceMemberOrder};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::collections::VecDeque;
use std::fmt::Debug;

pub(super) type ArbitrumApiImpl<DB> = ApiImpl<DB, ArbitrumHardfork, ArbitrumEvmConfig>;

fn precompile_env(
    tx: &ArbitrumTxEnv,
    custom_cfg: Option<&ArbitrumEvmConfig>,
) -> ArbitrumPrecompileEnv {
    let retryable = tx.retryable_redeem_tx();
    ArbitrumPrecompileEnv {
        execution_mode: custom_cfg.map(|c| c.execution_mode).unwrap_or_default(),
        classic_modexp_upgrades: custom_cfg.and_then(|c| c.classic_modexp_upgrades),
        classic_builtin_upgrades: custom_cfg.and_then(|c| c.classic_builtin_upgrades),
        current_tx_l1_gas_fees: U256::ZERO,
        current_tx_l1_gas_units: 0,
        current_l1_block_number: tx.context.current_l1_block_number,
        current_retryable_ticket: retryable
            .map(|retryable| retryable.ticket_id)
            .filter(|ticket_id| *ticket_id != B256::ZERO),
        current_refund_to: retryable.map(|retryable| retryable.refund_to),
        allow_debug_precompiles: custom_cfg.is_some_and(|cfg| cfg.allow_debug_precompiles),
        ape_yield: custom_cfg.is_some_and(|cfg| cfg.ape_yield),
        current_chain_config: custom_cfg.and_then(ArbitrumEvmConfig::chain_config_bytes),
        ..Default::default()
    }
}

impl<DB> ArbitrumApiImpl<DB> {
    pub(super) fn is_classic(&self) -> bool {
        self.evm_cfg
            .custom_cfg
            .as_ref()
            .is_some_and(|config| config.execution_mode == ArbitrumExecutionMode::Classic)
    }

    fn execution_env(
        &self,
        block_env: &BlockEnv,
        tx: &ArbitrumTxEnv,
    ) -> (BlockEnv, ArbitrumExecutionContext) {
        if !self.is_classic() {
            return Self::execution_env_for_tx(block_env, tx);
        }
        let mut env = block_env.clone();
        let mut context = ArbitrumExecutionContext::default();
        context.set_current_l2_context(block_env.number, 0);
        env.beneficiary = Address::ZERO;
        env.difficulty = U256::from(2_500_000_000_000_000u64);
        env.prevrandao = None;
        env.basefee = 0;
        (env, context)
    }

    fn cfg_for_tx(&self, tx: &ArbitrumTxEnv) -> CfgEnv<ArbitrumHardfork> {
        let mut cfg = self.evm_cfg.cfg.clone();
        if self.is_classic() {
            ArbitrumHardfork::Berlin.apply_cfg(&mut cfg);
            cfg.disable_eip7623 = true;
            cfg.disable_eip3607 = true;
            cfg.disable_nonce_check = true;
            cfg.disable_base_fee = true;
        } else if tx.context.current_arbos_version != 0 {
            ArbitrumHardfork::from_arbos_version(tx.context.current_arbos_version)
                .apply_cfg(&mut cfg);
        }
        // Nitro exempts Arbitrum from Ethereum's implicit EIP-7825 cap. Keep an
        // explicitly configured RPC cap; zero means unlimited.
        cfg.tx_gas_limit_cap = Some(
            cfg.tx_gas_limit_cap
                .filter(|&cap| cap != 0)
                .unwrap_or(u64::MAX)
                .saturating_add(tx.context.rpc_posting_gas),
        );
        if tx.is_retryable_redeem() {
            cfg.disable_balance_check = true;
            cfg.disable_nonce_check = true;
            cfg.disable_eip3607 = true;
            if tx.is_zero_gas_price_retryable() {
                cfg.disable_base_fee = true;
            }
        }
        cfg
    }

    fn execution_env_for_tx(
        block_env: &BlockEnv,
        tx: &ArbitrumTxEnv,
    ) -> (BlockEnv, ArbitrumExecutionContext) {
        let mut evm_block_env = block_env.clone();
        let mut execution_context = ArbitrumExecutionContext::default();
        execution_context.set_current_l2_context(block_env.number, block_env.basefee);

        if tx.context.current_l1_block_number != 0 {
            evm_block_env.number = U256::from(tx.context.current_l1_block_number);
        }
        // Nitro lowers the basefee to 0 only for unpriced messages
        // (`internal/ethapi/api.go` doCall); priced simulations keep the real
        // basefee so the BASEFEE / GASPRICE opcodes observe it.
        if tx.effective_gas_price(block_env.basefee as u128) == 0 {
            evm_block_env.basefee = 0;
        }
        evm_block_env.difficulty = U256::ONE;
        evm_block_env.prevrandao = Some(B256::with_last_byte(1));
        (evm_block_env, execution_context)
    }

    fn tx_context_for_block(&self, block: &BlockInfo) -> ArbitrumTxContext {
        if self.is_classic() {
            let upgrades = self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .and_then(|cfg| cfg.classic_builtin_upgrades)
                .or_else(|| ClassicBuiltinUpgrades::for_chain_id(self.evm_cfg.cfg.chain_id));
            let l1_number = block
                .other
                .get_deserialized::<U64>("l1BlockNumber")
                .and_then(Result::ok);
            let classic_l1_block_number = l1_number.zip(upgrades).map(|(l1, upgrades)| {
                // Before ArbOS 42, eth_call's request context clamps its L2
                // height to the inbox L1 height; later versions use the inbox.
                let l1 = l1.to::<u64>();
                if block.header.number < upgrades.arbos_42_block {
                    l1.max(block.header.number)
                } else {
                    l1
                }
            });
            return ArbitrumTxContext {
                classic_block_number: Some(block.header.number),
                classic_l1_block_number,
                ..Default::default()
            };
        }
        let legacy_zero_base_fee_until =
            configured_legacy_zero_base_fee_until(self.evm_cfg.custom_cfg.as_ref());
        let (current_l1_block_number, current_arbos_version) =
            header_l1_and_arbos_version(block, legacy_zero_base_fee_until);
        ArbitrumTxContext {
            current_l1_block_number,
            current_arbos_version,
            ..Default::default()
        }
    }

    fn transact_evm_commit<StateDB: DatabaseRef + DatabaseCommit>(
        &self,
        block_env: &BlockEnv,
        state: &mut StateDB,
        tx: ArbitrumTxEnv,
    ) -> Result<
        (ExecutionResult<HaltReason>, VecDeque<ArbitrumRetryTx>),
        EVMError<StateDB::Error, InvalidTransaction>,
    >
    where
        StateDB::Error: Sync + Send + 'static,
    {
        let (evm_block_env, execution_context) = self.execution_env(block_env, &tx);
        let precompile_env = precompile_env(&tx, self.evm_cfg.custom_cfg.as_ref());
        let mut evm = create_arbitrum_evm_from_state(
            evm_block_env,
            self.cfg_for_tx(&tx),
            &mut *state,
            NoOpInspector {},
            precompile_env,
            execution_context,
        )
        .map_err(EVMError::Database)?;

        let result = evm.transact_commit(tx)?;
        let scheduled = evm.ctx_mut().chain_mut().take_scheduled_retryables();
        Ok((result, scheduled))
    }

    fn inspect_evm_commit<StateDB: DatabaseRef + DatabaseCommit>(
        &self,
        block_env: &BlockEnv,
        state: &mut StateDB,
        tx: ArbitrumTxEnv,
        inspector: &mut TracingInspector,
    ) -> Result<
        (ExecutionResult<HaltReason>, VecDeque<ArbitrumRetryTx>),
        EVMError<StateDB::Error, InvalidTransaction>,
    >
    where
        StateDB::Error: Sync + Send + 'static,
    {
        let (evm_block_env, execution_context) = self.execution_env(block_env, &tx);
        let precompile_env = precompile_env(&tx, self.evm_cfg.custom_cfg.as_ref());
        let mut evm = create_arbitrum_evm_from_state(
            evm_block_env,
            self.cfg_for_tx(&tx),
            &mut *state,
            inspector,
            precompile_env,
            execution_context,
        )
        .map_err(EVMError::Database)?;

        let result = evm.inspect_tx_commit(tx)?;
        let scheduled = evm.ctx_mut().chain_mut().take_scheduled_retryables();
        Ok((result, scheduled))
    }

    fn run_scheduled_retryables<E>(
        context: &ArbitrumTxContext,
        root_result: ExecutionResult<HaltReason>,
        mut scheduled: VecDeque<ArbitrumRetryTx>,
        mut execute: impl FnMut(
            ArbitrumTxEnv,
        )
            -> Result<(ExecutionResult<HaltReason>, VecDeque<ArbitrumRetryTx>), E>,
    ) -> Result<(ExecutionResult<HaltReason>, Vec<Log>), E> {
        let (reason, mut gas, mut logs, output) = match root_result {
            ExecutionResult::Success {
                reason,
                gas,
                logs,
                output,
            } => (reason, gas, logs, output),
            result => return Ok((result, Vec::new())),
        };
        let root_logs = logs.clone();

        while let Some(retryable) = scheduled.pop_front() {
            let mut retryable_context = context.clone();
            retryable_context.gas_estimation = true;
            let (result, mut newly_scheduled) =
                execute(ArbitrumTxEnv::from_retryable(retryable, retryable_context))?;
            scheduled.append(&mut newly_scheduled);

            match result {
                ExecutionResult::Success {
                    gas: child_gas,
                    logs: child_logs,
                    ..
                } => {
                    gas = child_gas;
                    logs.extend(child_logs);
                }
                ExecutionResult::Revert {
                    gas,
                    logs: child_logs,
                    output,
                } => {
                    logs.extend(child_logs);
                    return Ok((ExecutionResult::Revert { gas, logs, output }, root_logs));
                }
                ExecutionResult::Halt {
                    reason,
                    gas,
                    logs: child_logs,
                } => {
                    logs.extend(child_logs);
                    return Ok((ExecutionResult::Halt { reason, gas, logs }, root_logs));
                }
            }
        }

        Ok((
            ExecutionResult::Success {
                reason,
                gas,
                logs,
                output,
            },
            root_logs,
        ))
    }

    fn transact_arbitrum_commit<StateDB: DatabaseRef>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        submit: ArbitrumTxEnv,
    ) -> Result<(ExecutionResult<HaltReason>, Vec<Log>), EVMError<StateDB::Error, InvalidTransaction>>
    where
        StateDB::Error: Sync + Send + 'static,
    {
        let context = submit.context.clone();
        let mut state = CacheDB::new(state);
        let (root_result, scheduled) = self.transact_evm_commit(block_env, &mut state, submit)?;
        Self::run_scheduled_retryables(&context, root_result, scheduled, |retryable| {
            self.transact_evm_commit(block_env, &mut state, retryable)
        })
    }

    pub(super) fn transact_arbitrum<StateDB: DatabaseRef>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        submit: ArbitrumTxEnv,
    ) -> Result<(ExecutionResult<HaltReason>, Vec<Log>), EVMError<StateDB::Error, InvalidTransaction>>
    where
        StateDB::Error: Sync + Send + 'static,
    {
        if submit.submit_retryable_tx().is_some() {
            return self.transact_arbitrum_commit(block_env, state, submit);
        }
        let (evm_block_env, execution_context) = self.execution_env(block_env, &submit);
        let precompile_env = precompile_env(&submit, self.evm_cfg.custom_cfg.as_ref());
        let mut evm = create_arbitrum_evm_from_state(
            evm_block_env,
            self.cfg_for_tx(&submit),
            &state,
            NoOpInspector {},
            precompile_env,
            execution_context,
        )
        .map_err(EVMError::Database)?;

        let (root_result, scheduled) = evm.transact_read_only(submit)?;
        if scheduled.is_empty() {
            return Ok((root_result, Vec::new()));
        }
        let submit = evm.ctx().tx().clone();
        drop(evm);
        self.transact_arbitrum_commit(block_env, state, submit)
    }

    fn inspect_arbitrum<StateDB: DatabaseRef + DatabaseCommit>(
        &self,
        block_env: &BlockEnv,
        state: &mut StateDB,
        submit: ArbitrumTxEnv,
        inspector: &mut TracingInspector,
    ) -> Result<(ExecutionResult<HaltReason>, Vec<Log>), EVMError<StateDB::Error, InvalidTransaction>>
    where
        StateDB::Error: Sync + Send + 'static,
    {
        let context = submit.context.clone();
        let (root_result, scheduled) =
            self.inspect_evm_commit(block_env, state, submit, inspector)?;
        Self::run_scheduled_retryables(&context, root_result, scheduled, |retryable| {
            self.inspect_evm_commit(block_env, state, retryable, inspector)
        })
    }

    fn record_virtual_trace(
        inspector: &mut TracingInspector,
        tx: &ArbitrumTxEnv,
        result: &ExecutionResult<HaltReason>,
        root_logs: &[Log],
    ) {
        let (success, status, output, gas_used) = match result {
            ExecutionResult::Success { output, gas, .. } => {
                let output = match output {
                    Output::Call(bytes) => bytes.clone(),
                    Output::Create(bytes, _) => bytes.clone(),
                };
                (
                    true,
                    Some(InstructionResult::Return),
                    output,
                    gas.total_gas_spent(),
                )
            }
            ExecutionResult::Revert { output, gas, .. } => (
                false,
                Some(InstructionResult::Revert),
                output.clone(),
                gas.total_gas_spent(),
            ),
            ExecutionResult::Halt { gas, .. } => (
                false,
                Some(InstructionResult::FatalExternalError),
                Bytes::new(),
                gas.total_gas_spent(),
            ),
        };

        let (address, kind) = match tx.kind() {
            TxKind::Call(to) => (to, CallKind::Call),
            TxKind::Create => (Address::ZERO, CallKind::Create),
        };
        let nodes = inspector.traces_mut().nodes_mut();
        let mut root = revm_inspectors::tracing::types::CallTraceNode {
            idx: 0,
            trace: CallTrace {
                depth: 0,
                success,
                caller: tx.caller(),
                address,
                maybe_precompile: Some(true),
                kind,
                value: tx.value(),
                data: tx.input().clone(),
                output,
                gas_used,
                gas_limit: tx.gas_limit(),
                status,
                ..Default::default()
            },
            ..Default::default()
        };
        for (index, log) in root_logs.iter().cloned().enumerate() {
            root.logs
                .push(CallLog::from(log).with_position(0).with_index(index as u64));
            root.ordering.push(TraceMemberOrder::Log(index));
        }

        let has_recorded_child = nodes.iter().any(|node| {
            node.trace.gas_limit != 0
                || node.trace.gas_used != 0
                || !node.trace.data.is_empty()
                || !node.trace.output.is_empty()
                || node.trace.caller != Address::ZERO
                || node.trace.address != Address::ZERO
                || !node.children.is_empty()
                || !node.logs.is_empty()
        });

        if !has_recorded_child {
            if nodes.is_empty() {
                nodes.push(root);
            } else {
                nodes[0] = root;
            }
            return;
        }

        let child_roots = nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| node.parent.is_none().then_some(index + 1))
            .collect::<Vec<_>>();
        for node in nodes.iter_mut() {
            node.idx += 1;
            node.parent = node.parent.map(|parent| parent + 1).or(Some(0));
            node.children.iter_mut().for_each(|child| *child += 1);
            node.trace.depth += 1;
        }
        root.children.extend(child_roots.iter().copied());
        for index in 0..child_roots.len() {
            root.ordering.push(TraceMemberOrder::Call(index));
        }
        nodes.insert(0, root);
    }
}

// create_txn_env reuses mainnet's free function; execution uses Arbitrum
// precompiles. apply_pre_execution_changes keeps the trait default (no-op) —
// see module doc.
impl<DB> EvmExecutor for ArbitrumApiImpl<DB>
where
    DB: BlockIndex + Sync + Send + 'static,
{
    type Tx = ArbitrumTxEnv;
    type TransactionError = InvalidTransaction;
    type EvmHaltReason = HaltReason;

    fn create_txn_env<StateDB: DatabaseRef>(
        &self,
        block: &BlockInfo,
        block_env: &BlockEnv,
        request: CallRequest,
        db: StateDB,
        chain_id: u64,
    ) -> RpcResult<Self::Tx> {
        let add_posting_gas = !self.is_classic() && block_env.basefee != 0 && request.gas.is_none();
        let mut base =
            create_mainnet_txn_env(block_env, self.evm_cfg.cfg.clone(), request, &db, chain_id)?;
        let mut context = self.tx_context_for_block(block);
        if add_posting_gas {
            if let Some(pricing) = db.try_read_pricing().map_err(|err| {
                rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, err.to_string())
            })? {
                context.rpc_posting_gas = pricing.rpc_posting_gas(&base, block_env.basefee);
                base.gas_limit = base.gas_limit.saturating_add(context.rpc_posting_gas);
            }
        }
        Ok(ArbitrumTxEnv::new(base, context))
    }

    fn transact<StateDB: DatabaseRef + Debug>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    > {
        match self.node_interface_action(block_env, &state, &tx)? {
            Some(NodeInterfaceAction::Return(result)) => Ok(result),
            Some(NodeInterfaceAction::Replace(submit)) => self
                .transact_arbitrum(block_env, state, submit)
                .map(|(result, _)| result),
            None => self
                .transact_arbitrum(block_env, state, tx)
                .map(|(result, _)| result),
        }
    }

    /// Reuses a single `ArbitrumEvm` across independent read-only calls sharing
    /// `block_env` and `state` (`contractMultiCall` / `eth_multiCall`), avoiding
    /// repeated ArbOS version/feature DB lookups, instruction table creation,
    /// precompile initialization, and `CacheDB` commits per subcall.
    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        f: impl FnOnce(&mut CallExecutor<'_, Self, StateDB>) -> R,
    ) -> R
    where
        StateDB: DatabaseRef + Debug + Clone,
        StateDB::Error: Sync + Send + 'static,
    {
        let is_classic = self.is_classic();
        let base_cap = self
            .evm_cfg
            .cfg
            .tx_gas_limit_cap
            .filter(|&cap| cap != 0)
            .unwrap_or(u64::MAX);
        let mut cached_evm = None;

        f(&mut |tx| {
            match self.node_interface_action(block_env, &state, &tx)? {
                Some(NodeInterfaceAction::Return(result)) => return Ok(result),
                Some(NodeInterfaceAction::Replace(submit)) => {
                    return self
                        .transact_arbitrum(block_env, state.clone(), submit)
                        .map(|(result, _)| result);
                }
                None => {}
            }

            if tx.is_retryable_redeem() || tx.submit_retryable_tx().is_some() {
                return self
                    .transact_arbitrum(block_env, state.clone(), tx)
                    .map(|(result, _)| result);
            }

            if cached_evm.is_none() {
                let (evm_block_env, execution_context) = self.execution_env(block_env, &tx);
                let precompile_env = precompile_env(&tx, self.evm_cfg.custom_cfg.as_ref());
                let evm = create_arbitrum_evm_from_state(
                    evm_block_env,
                    self.cfg_for_tx(&tx),
                    state.clone(),
                    NoOpInspector {},
                    precompile_env,
                    execution_context,
                )
                .map_err(EVMError::Database)?;
                cached_evm = Some((tx.context.current_arbos_version, evm));
            }

            let (cached_arbos_version, evm) = cached_evm.as_mut().expect("initialized above");
            if *cached_arbos_version != tx.context.current_arbos_version {
                return self
                    .transact_arbitrum(block_env, state.clone(), tx)
                    .map(|(result, _)| result);
            }

            if !is_classic {
                evm.inner.ctx.block.number = if tx.context.current_l1_block_number != 0 {
                    U256::from(tx.context.current_l1_block_number)
                } else {
                    block_env.number
                };
                evm.inner.ctx.block.basefee =
                    if tx.effective_gas_price(block_env.basefee as u128) == 0 {
                        0
                    } else {
                        block_env.basefee
                    };
                evm.inner
                    .precompiles
                    .set_current_l1_block_number(tx.context.current_l1_block_number);
            }
            evm.inner.ctx.cfg.tx_gas_limit_cap =
                Some(base_cap.saturating_add(tx.context.rpc_posting_gas));

            let (root_result, scheduled) = evm.transact_read_only(tx)?;
            if scheduled.is_empty() {
                return Ok(root_result);
            }
            let replay_tx = evm.ctx().tx().clone();
            self.transact_arbitrum_commit(block_env, state.clone(), replay_tx)
                .map(|(result, _)| result)
        })
    }

    fn inspect_tx_commit<
        StateDB: DatabaseRef + DatabaseCommit + Debug,
        R,
        F: FnOnce(TracingInspector) -> R,
    >(
        &self,
        block_env: &BlockEnv,
        mut state: StateDB,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Self::Tx,
    ) -> Result<
        (ExecutionResult<Self::EvmHaltReason>, R),
        EVMError<StateDB::Error, Self::TransactionError>,
    > {
        let mut inspector = TracingInspector::new(inspector_cfg);
        if let Some(action) = self.node_interface_action(block_env, &state, &tx)? {
            let (result, root_logs) = match action {
                NodeInterfaceAction::Return(result) => (result, Vec::new()),
                NodeInterfaceAction::Replace(submit) => {
                    self.inspect_arbitrum(block_env, &mut state, submit, &mut inspector)?
                }
            };
            Self::record_virtual_trace(&mut inspector, &tx, &result, &root_logs);
            return Ok((result, inspector_collect(inspector)));
        }
        let (result, _) = self.inspect_arbitrum(block_env, &mut state, tx, &mut inspector)?;
        Ok((result, inspector_collect(inspector)))
    }
}

impl<DB> ApiCore for ArbitrumApiImpl<DB> where DB: BlockIndex + Sync + Send + 'static {}

impl TxSetter for ArbitrumTxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.base.gas_limit = gas_limit;
    }

    fn set_gas_estimation(&mut self) {
        self.context.gas_estimation = true;
    }
}

impl<DB> GasFeeHandler for ArbitrumApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Tx = ArbitrumTxEnv;

    fn consensus_tx_gas_limit_cap(
        &self,
        _spec: revm::primitives::hardfork::SpecId,
        _block_env: &BlockEnv,
    ) -> u64 {
        u64::MAX
    }

    fn gas_allowance<StateDB: DatabaseRef>(
        &self,
        _request: &CallRequest,
        tx: &Self::Tx,
        state: &StateDB,
        _block_env: &BlockEnv,
    ) -> RpcResult<u64> {
        if tx.is_retryable_redeem() {
            return Ok(u64::MAX);
        }

        let caller = state.basic_ref(tx.caller()).map_err(|err| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, err.to_string())
        })?;
        let balance = caller
            .map(|account| account.balance)
            .unwrap_or_default()
            .checked_sub(tx.value())
            .ok_or_else(|| {
                rpc_error_with_code(
                    DebankErrorCode::BalanceExhausted as i32,
                    "Insufficient funds".to_string(),
                )
            })?;
        Ok(balance
            .checked_div(U256::from(tx.gas_price()))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(u64::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_chains::arbitrum::arbos_state::ARBOS_STATE_ADDRESS;
    use leafage_evm_chains::arbitrum::precompile::NODE_INTERFACE_ADDRESS;
    use revm::bytecode::Bytecode;
    use revm::context::either::Either;
    use revm::context::result::{ResultGas, SuccessReason};
    use revm::context::transaction::{Authorization, RecoveredAuthority, RecoveredAuthorization};
    use revm::context::TxEnv;
    use revm::database::{CacheDB, EmptyDB};
    use revm::primitives::keccak256;
    use revm::state::AccountInfo;
    use revm::ExecuteEvm;

    #[derive(Clone, Copy, Debug)]
    struct TestBlockIndex;

    impl BlockIndex for TestBlockIndex {
        type Error = core::convert::Infallible;

        fn get_block_by_id(
            &self,
            _: leafage_evm_types::BlockId,
        ) -> Result<Option<BlockInfo>, Self::Error> {
            Ok(None)
        }
    }

    fn test_api(default_hardfork: ArbitrumHardfork) -> ArbitrumApiImpl<TestBlockIndex> {
        ArbitrumApiImpl::new(
            TestBlockIndex,
            CfgEnv::new_with_spec(default_hardfork),
            None,
            None,
            None,
            None,
            true,
            false,
            "test".to_string(),
            100,
            None,
            None,
            None,
        )
    }

    fn tx_at_arbos_version(version: u64) -> ArbitrumTxEnv {
        ArbitrumTxEnv::new(
            TxEnv::default(),
            ArbitrumTxContext {
                current_arbos_version: version,
                ..Default::default()
            },
        )
    }

    #[test]
    fn classic_ignores_nitro_header_metadata_and_version() {
        let mut api = test_api(ArbitrumHardfork::Osaka);
        api.evm_cfg.cfg.chain_id = 42161;
        api.evm_cfg.custom_cfg = Some(ArbitrumEvmConfig {
            execution_mode: ArbitrumExecutionMode::Classic,
            ..Default::default()
        });
        let tx = tx_at_arbos_version(60);
        assert_eq!(api.cfg_for_tx(&tx).spec, ArbitrumHardfork::Berlin);
        let block_env = BlockEnv {
            number: U256::from(4198902),
            basefee: 99,
            ..Default::default()
        };
        let (env, ctx) = api.execution_env(&block_env, &tx);
        assert_eq!(env.beneficiary, Address::ZERO);
        assert_eq!(env.difficulty, U256::from(2_500_000_000_000_000u64));
        assert_eq!(env.basefee, 0);
        assert_eq!(ctx.current_l2_block_number(), Some(block_env.number));
        let mut block = BlockInfo::default();
        block.header.number = 2_965_602;
        assert_eq!(
            api.tx_context_for_block(&block).classic_block_number,
            Some(2_965_602)
        );
        assert_eq!(
            api.tx_context_for_block(&block).classic_l1_block_number,
            None
        );
        for (l2, l1, expected) in [
            (0, 0, 0),
            (481, 12_562_043, 12_562_043),
            (662_404, 1, 662_404),
            (662_405, 1, 1),
            (20_000_000, 15_320_447, 15_320_447),
        ] {
            block.header.number = l2;
            block
                .other
                .insert("l1BlockNumber".into(), serde_json::json!(U64::from(l1)));
            let context = api.tx_context_for_block(&block);
            assert_eq!(context.classic_block_number, Some(l2));
            assert_eq!(context.classic_l1_block_number, Some(expected));
        }
        assert_eq!(
            precompile_env(&tx, api.evm_cfg.custom_cfg.as_ref()).execution_mode,
            ArbitrumExecutionMode::Classic
        );
    }

    #[test]
    fn cfg_for_tx_selects_hardfork_from_arbos_version() {
        let api = test_api(ArbitrumHardfork::Prague);
        for (version, expected) in [
            (1, ArbitrumHardfork::London),
            (10, ArbitrumHardfork::London),
            (11, ArbitrumHardfork::Shanghai),
            (19, ArbitrumHardfork::Shanghai),
            (20, ArbitrumHardfork::Cancun),
            (39, ArbitrumHardfork::Cancun),
            (40, ArbitrumHardfork::Prague),
            (49, ArbitrumHardfork::Prague),
            (50, ArbitrumHardfork::Osaka),
            (61, ArbitrumHardfork::Osaka),
            (u64::MAX, ArbitrumHardfork::Osaka),
        ] {
            assert_eq!(api.cfg_for_tx(&tx_at_arbos_version(version)).spec, expected);
        }
    }

    #[test]
    fn cfg_for_tx_updates_fork_dependent_gas_params_at_boundaries() {
        let api = test_api(ArbitrumHardfork::London);
        for (version, initcode_cost, auth_refund, floor_cost_per_token) in [
            (10, 0, 0, 0),
            (11, 4, 0, 0),
            (19, 4, 0, 0),
            (20, 4, 0, 0),
            (39, 4, 0, 0),
            (40, 4, 12_500, 10),
            (49, 4, 12_500, 10),
            (50, 4, 12_500, 10),
        ] {
            let cfg = api.cfg_for_tx(&tx_at_arbos_version(version));
            assert_eq!(
                cfg.gas_params.tx_initcode_cost(33),
                initcode_cost,
                "wrong initcode cost at ArbOS {version}",
            );
            assert_eq!(
                cfg.gas_params.tx_eip7702_auth_refund_regular(),
                auth_refund,
                "wrong EIP-7702 refund at ArbOS {version}",
            );
            assert_eq!(
                cfg.gas_params.tx_floor_cost_per_token(),
                floor_cost_per_token,
                "wrong calldata floor cost at ArbOS {version}",
            );
        }
    }

    #[test]
    fn rpc_gas_cap_clamps_request_before_arbitrum_execution() {
        let block_env = BlockEnv {
            gas_limit: 30_000_000,
            ..Default::default()
        };
        for (configured_cap, requested_gas, expected_gas) in [
            (None, None, 30_000_000),
            (None, Some(30_000_001), 30_000_000),
            (Some(25_000_000), None, 25_000_000),
            (Some(25_000_000), Some(25_000_000), 25_000_000),
            (Some(25_000_000), Some(25_000_001), 25_000_000),
            (Some(0), None, 30_000_000),
        ] {
            let mut api = test_api(ArbitrumHardfork::Osaka);
            api.evm_cfg.cfg.tx_gas_limit_cap = configured_cap;
            let mut request = CallRequest::default();
            request.gas = requested_gas;
            let tx = api
                .create_txn_env(
                    &BlockInfo::default(),
                    &block_env,
                    request,
                    EmptyDB::default(),
                    1,
                )
                .expect("create Arbitrum transaction environment");
            assert_eq!(
                tx.base.gas_limit, expected_gas,
                "wrong gas limit for configured cap {configured_cap:?} and request {requested_gas:?}",
            );
            assert_eq!(
                api.cfg_for_tx(&tx).tx_gas_limit_cap,
                Some(configured_cap.filter(|&cap| cap != 0).unwrap_or(u64::MAX)),
                "wrong execution cap for configured cap {configured_cap:?}",
            );
        }
    }

    #[test]
    fn configured_hardfork_is_only_fallback_without_arbos_version() {
        let api = test_api(ArbitrumHardfork::Osaka);
        assert_eq!(
            api.cfg_for_tx(&tx_at_arbos_version(0)).spec,
            ArbitrumHardfork::Osaka
        );
        assert_eq!(
            api.cfg_for_tx(&tx_at_arbos_version(10)).spec,
            ArbitrumHardfork::London
        );
        assert_eq!(
            api.cfg_for_tx(&tx_at_arbos_version(40)).spec,
            ArbitrumHardfork::Prague
        );
    }

    fn arbos_version_slot() -> U256 {
        let key = [0u8; 32];
        let hashed = keccak256(&key[..31]);
        let mut slot = [0u8; 32];
        slot[..31].copy_from_slice(&hashed[..31]);
        U256::from_be_bytes(slot)
    }

    fn execute_probe(
        header_arbos_version: u64,
        state_arbos_version: u64,
        default_hardfork: ArbitrumHardfork,
        code: &'static [u8],
    ) -> ExecutionResult<HaltReason> {
        let target = Address::with_last_byte(0x22);
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            arbos_version_slot(),
            U256::from(state_arbos_version),
        )
        .expect("write ArbOS version");
        db.insert_account_info(
            target,
            AccountInfo {
                code: Some(Bytecode::new_legacy(Bytes::from_static(code))),
                ..Default::default()
            },
        );
        let mut tx = tx_at_arbos_version(header_arbos_version);
        tx.base.kind = TxKind::Call(target);
        tx.base.gas_limit = 2_000_000;
        let cfg = test_api(default_hardfork).cfg_for_tx(&tx);
        let mut evm = create_arbitrum_evm_from_state(
            BlockEnv {
                gas_limit: 30_000_000,
                ..Default::default()
            },
            cfg,
            db,
            NoOpInspector {},
            ArbitrumPrecompileEnv::default(),
            ArbitrumExecutionContext::default(),
        )
        .expect("create Arbitrum EVM");
        evm.transact(tx).expect("execute opcode probe").result
    }

    fn execute_clz(
        header_arbos_version: u64,
        state_arbos_version: u64,
        default_hardfork: ArbitrumHardfork,
    ) -> ExecutionResult<HaltReason> {
        execute_probe(
            header_arbos_version,
            state_arbos_version,
            default_hardfork,
            &[0x60, 0x01, 0x1e, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3],
        )
    }

    fn execute_tx_at_arbos_version(
        version: u64,
        base: TxEnv,
    ) -> Result<ExecutionResult<HaltReason>, InvalidTransaction> {
        execute_tx_with_db_at_arbos_version(
            version,
            base,
            CacheDB::new(EmptyDB::default()),
            ArbitrumHardfork::Prague,
        )
    }

    fn execute_tx_with_db_at_arbos_version(
        version: u64,
        base: TxEnv,
        mut db: CacheDB<EmptyDB>,
        default_hardfork: ArbitrumHardfork,
    ) -> Result<ExecutionResult<HaltReason>, InvalidTransaction> {
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            arbos_version_slot(),
            U256::from(version),
        )
        .expect("write ArbOS version");
        let tx = ArbitrumTxEnv::new(
            base,
            ArbitrumTxContext {
                current_arbos_version: version,
                ..Default::default()
            },
        );
        let cfg = test_api(default_hardfork).cfg_for_tx(&tx);
        let mut evm = create_arbitrum_evm_from_state(
            BlockEnv {
                gas_limit: 100_000_000,
                ..Default::default()
            },
            cfg,
            db,
            NoOpInspector {},
            ArbitrumPrecompileEnv::default(),
            ArbitrumExecutionContext::default(),
        )
        .expect("create Arbitrum EVM");
        match evm.transact(tx) {
            Ok(result) => Ok(result.result),
            Err(EVMError::Transaction(err)) => Err(err),
            Err(err) => panic!("unexpected execution error: {err:?}"),
        }
    }

    #[test]
    fn eip7702_transaction_type_activates_at_arbos_40() {
        let tx = || TxEnv {
            tx_type: 4,
            chain_id: Some(1),
            gas_limit: 100_000,
            kind: TxKind::Call(Address::with_last_byte(0x22)),
            ..Default::default()
        };

        assert_eq!(
            execute_tx_at_arbos_version(39, tx()),
            Err(InvalidTransaction::Eip7702NotSupported),
        );
        assert_eq!(
            execute_tx_at_arbos_version(40, tx()),
            Err(InvalidTransaction::EmptyAuthorizationList),
        );
    }

    #[test]
    fn eip7702_existing_authority_refund_uses_arbos_40_gas_table() {
        let authority = Address::with_last_byte(0x11);
        let delegate = Address::with_last_byte(0x22);
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(authority, AccountInfo::default());
        let authorization = RecoveredAuthorization::new_unchecked(
            Authorization {
                chain_id: U256::from(1),
                address: delegate,
                nonce: 0,
            },
            RecoveredAuthority::Valid(authority),
        );
        let result = execute_tx_with_db_at_arbos_version(
            40,
            TxEnv {
                tx_type: 4,
                chain_id: Some(1),
                gas_limit: 100_000,
                kind: TxKind::Call(delegate),
                authorization_list: vec![Either::Right(authorization)],
                ..Default::default()
            },
            db,
            ArbitrumHardfork::London,
        )
        .expect("execute EIP-7702 transaction");

        assert_eq!(result.tx_gas_used(), 36_800);
    }

    #[test]
    fn arbitrum_osaka_does_not_reject_mainnet_eip7825_plus_one() {
        let cap = revm::primitives::eip7825::TX_GAS_LIMIT_CAP;
        for gas_limit in [cap, cap + 1] {
            let result = execute_tx_at_arbos_version(
                50,
                TxEnv {
                    gas_limit,
                    kind: TxKind::Call(Address::with_last_byte(0x22)),
                    ..Default::default()
                },
            );
            assert!(
                matches!(result, Ok(ExecutionResult::Success { .. })),
                "Arbitrum must accept a call with gas limit {gas_limit}, got {result:?}",
            );
        }
    }

    #[test]
    fn arbitrum_osaka_preserves_explicit_rpc_gas_cap() {
        let rpc_cap = 100_000_000;
        let mut api = test_api(ArbitrumHardfork::Prague);
        api.evm_cfg.cfg.tx_gas_limit_cap = Some(rpc_cap);
        let tx = ArbitrumTxEnv::new(
            TxEnv {
                gas_limit: rpc_cap + 1,
                kind: TxKind::Call(Address::with_last_byte(0x22)),
                ..Default::default()
            },
            ArbitrumTxContext {
                current_arbos_version: 50,
                ..Default::default()
            },
        );
        let cfg = api.cfg_for_tx(&tx);
        assert_eq!(cfg.tx_gas_limit_cap, Some(rpc_cap));

        let mut evm = create_arbitrum_evm_from_state(
            BlockEnv {
                gas_limit: rpc_cap + 1,
                ..Default::default()
            },
            cfg,
            CacheDB::new(EmptyDB::default()),
            NoOpInspector {},
            ArbitrumPrecompileEnv::default(),
            ArbitrumExecutionContext::default(),
        )
        .expect("create Arbitrum EVM");

        assert_eq!(
            evm.transact(tx),
            Err(EVMError::Transaction(
                InvalidTransaction::TxGasLimitGreaterThanCap {
                    gas_limit: rpc_cap + 1,
                    cap: rpc_cap,
                }
            )),
        );
    }

    #[test]
    fn opcode_activation_matches_each_arbos_boundary() {
        let cases: [(u64, u64, &'static [u8]); 3] = [
            // PUSH0; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN
            (
                10,
                11,
                &[0x5f, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3],
            ),
            // TSTORE(0, 1); TLOAD(0); MSTORE(0); RETURN(0, 32)
            (
                19,
                20,
                &[
                    0x60, 0x01, 0x60, 0x00, 0x5d, 0x60, 0x00, 0x5c, 0x60, 0x00, 0x52, 0x60, 0x20,
                    0x60, 0x00, 0xf3,
                ],
            ),
            // CLZ(1); MSTORE(0); RETURN(0, 32)
            (
                49,
                50,
                &[0x60, 0x01, 0x1e, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3],
            ),
        ];

        for (before, activation, code) in cases {
            assert!(matches!(
                execute_probe(before, before, ArbitrumHardfork::Prague, code),
                ExecutionResult::Halt { .. }
            ));
            assert!(matches!(
                execute_probe(activation, activation, ArbitrumHardfork::Prague, code),
                ExecutionResult::Success { .. }
            ));
        }
    }

    #[test]
    fn clz_activates_at_arbos_50() {
        assert!(matches!(
            execute_clz(49, 49, ArbitrumHardfork::Prague),
            ExecutionResult::Halt { .. }
        ));
        match execute_clz(50, 50, ArbitrumHardfork::Prague) {
            ExecutionResult::Success {
                output: Output::Call(output),
                ..
            } => {
                let mut expected = [0u8; 32];
                expected[31] = 255;
                assert_eq!(output.as_ref(), expected);
            }
            result => panic!("expected CLZ success, got {result:?}"),
        }
    }

    #[test]
    fn state_arbos_override_does_not_change_header_selected_hardfork() {
        assert!(matches!(
            execute_clz(49, 50, ArbitrumHardfork::Prague),
            ExecutionResult::Halt { .. }
        ));
        assert!(matches!(
            execute_clz(50, 49, ArbitrumHardfork::Prague),
            ExecutionResult::Success { .. }
        ));
    }

    #[test]
    fn configured_hardfork_does_not_override_header_selected_hardfork() {
        assert!(matches!(
            execute_clz(49, 49, ArbitrumHardfork::Osaka),
            ExecutionResult::Halt { .. }
        ));
        assert!(matches!(
            execute_clz(50, 50, ArbitrumHardfork::London),
            ExecutionResult::Success { .. }
        ));
    }

    #[test]
    fn execution_env_for_tx_matches_arbitrum_contexts() {
        let mut block_env = BlockEnv {
            number: U256::from(123_456u64),
            basefee: 10_000_000,
            difficulty: U256::ZERO,
            prevrandao: Some(B256::ZERO),
            ..Default::default()
        };
        block_env.timestamp = U256::from(1_700_000_000u64);

        let tx = ArbitrumTxEnv::new(
            TxEnv::default(),
            ArbitrumTxContext {
                current_l1_block_number: 99_999,
                ..Default::default()
            },
        );

        let (evm_block_env, execution_context) =
            ArbitrumApiImpl::<()>::execution_env_for_tx(&block_env, &tx);
        assert_eq!(evm_block_env.number, U256::from(99_999u64));
        assert_eq!(evm_block_env.basefee, 0);
        assert_eq!(evm_block_env.difficulty, U256::ONE);
        assert_eq!(evm_block_env.prevrandao, Some(B256::with_last_byte(1)));

        assert_eq!(
            execution_context.current_l2_block_number(),
            Some(U256::from(123_456u64))
        );
        assert_eq!(execution_context.current_l2_basefee(), Some(10_000_000));
    }

    #[test]
    fn execution_env_for_tx_keeps_basefee_for_priced_tx() {
        let block_env = BlockEnv {
            number: U256::from(123_456u64),
            basefee: 10_000_000,
            ..Default::default()
        };
        let tx = ArbitrumTxEnv::new(
            TxEnv {
                gas_price: 20_000_000,
                ..Default::default()
            },
            ArbitrumTxContext {
                current_l1_block_number: 99_999,
                ..Default::default()
            },
        );

        let (evm_block_env, execution_context) =
            ArbitrumApiImpl::<()>::execution_env_for_tx(&block_env, &tx);
        assert_eq!(evm_block_env.basefee, 10_000_000);
        assert_eq!(execution_context.current_l2_basefee(), Some(10_000_000));
    }

    #[test]
    fn execution_env_for_tx_keeps_l2_number_when_l1_number_is_unknown() {
        let block_env = BlockEnv {
            number: U256::from(123_456u64),
            basefee: 10_000_000,
            ..Default::default()
        };
        let tx = ArbitrumTxEnv::new(
            TxEnv::default(),
            ArbitrumTxContext {
                current_l1_block_number: 0,
                ..Default::default()
            },
        );

        let (evm_block_env, _) = ArbitrumApiImpl::<()>::execution_env_for_tx(&block_env, &tx);
        assert_eq!(evm_block_env.number, U256::from(123_456u64));
        assert_eq!(evm_block_env.basefee, 0);
        assert_eq!(evm_block_env.prevrandao, Some(B256::with_last_byte(1)));
    }

    #[test]
    fn virtual_node_interface_result_records_root_trace() {
        let tx = ArbitrumTxEnv::new(
            TxEnv {
                caller: Address::with_last_byte(1),
                kind: TxKind::Call(NODE_INTERFACE_ADDRESS),
                gas_limit: 10_000,
                data: Bytes::from_static(&[0xaa, 0xbb, 0xcc, 0xdd]),
                ..Default::default()
            },
            ArbitrumTxContext::default(),
        );
        let output = Bytes::from_static(&[1, 2, 3]);
        let result = ExecutionResult::Success {
            reason: SuccessReason::Return,
            gas: ResultGas::default().with_total_gas_spent(123),
            logs: Vec::new(),
            output: Output::Call(output.clone()),
        };
        let mut inspector = TracingInspector::new(TracingInspectorConfig::default_parity());

        ArbitrumApiImpl::<()>::record_virtual_trace(&mut inspector, &tx, &result, &[]);

        let traces = inspector.into_traces().into_nodes();
        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].trace.caller, tx.caller());
        assert_eq!(traces[0].trace.address, NODE_INTERFACE_ADDRESS);
        assert_eq!(traces[0].trace.data, tx.input().clone());
        assert_eq!(traces[0].trace.output, output);
        assert_eq!(traces[0].trace.gas_used, 123);
        assert!(traces[0].trace.success);
    }

    #[test]
    fn virtual_node_interface_trace_wraps_existing_child_trace() {
        let tx = ArbitrumTxEnv::new(
            TxEnv {
                caller: Address::with_last_byte(1),
                kind: TxKind::Call(NODE_INTERFACE_ADDRESS),
                gas_limit: 10_000,
                data: Bytes::from_static(&[0xaa, 0xbb, 0xcc, 0xdd]),
                ..Default::default()
            },
            ArbitrumTxContext::default(),
        );
        let result = ExecutionResult::Success {
            reason: SuccessReason::Return,
            gas: ResultGas::default().with_total_gas_spent(123),
            logs: Vec::new(),
            output: Output::Call(Bytes::from_static(&[1, 2, 3])),
        };
        let mut inspector = TracingInspector::new(TracingInspectorConfig::default_parity());
        inspector.traces_mut().nodes_mut()[0].trace = CallTrace {
            depth: 0,
            caller: Address::with_last_byte(2),
            address: Address::with_last_byte(3),
            gas_limit: 9_000,
            ..Default::default()
        };

        ArbitrumApiImpl::<()>::record_virtual_trace(&mut inspector, &tx, &result, &[]);

        let traces = inspector.into_traces().into_nodes();
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0].trace.address, NODE_INTERFACE_ADDRESS);
        assert_eq!(traces[0].children, vec![1]);
        assert_eq!(traces[1].parent, Some(0));
        assert_eq!(traces[1].trace.depth, 1);
        assert_eq!(traces[1].trace.address, Address::with_last_byte(3));
    }

    #[test]
    fn virtual_node_interface_trace_wraps_each_scheduled_transaction() {
        let tx = ArbitrumTxEnv::new(
            TxEnv {
                kind: TxKind::Call(NODE_INTERFACE_ADDRESS),
                gas_limit: 10_000,
                ..Default::default()
            },
            ArbitrumTxContext::default(),
        );
        let result = ExecutionResult::Success {
            reason: SuccessReason::Return,
            gas: ResultGas::default().with_total_gas_spent(123),
            logs: Vec::new(),
            output: Output::Call(Bytes::new()),
        };
        let mut inspector = TracingInspector::new(TracingInspectorConfig::default_parity());
        let nodes = inspector.traces_mut().nodes_mut();
        nodes[0].trace.gas_limit = 1;
        nodes.push(revm_inspectors::tracing::types::CallTraceNode {
            idx: 1,
            parent: Some(0),
            trace: CallTrace {
                depth: 1,
                gas_limit: 1,
                ..Default::default()
            },
            ..Default::default()
        });
        nodes[0].children.push(1);
        nodes.push(revm_inspectors::tracing::types::CallTraceNode {
            idx: 2,
            trace: CallTrace {
                gas_limit: 1,
                ..Default::default()
            },
            ..Default::default()
        });

        ArbitrumApiImpl::<()>::record_virtual_trace(&mut inspector, &tx, &result, &[]);

        let traces = inspector.into_traces().into_nodes();
        assert_eq!(traces[0].children, vec![1, 3]);
        assert_eq!(traces[1].parent, Some(0));
        assert_eq!(traces[2].parent, Some(1));
        assert_eq!(traces[3].parent, Some(0));
    }

    #[test]
    fn with_call_executor_matches_transact_and_skips_beneficiary_reads() {
        use revm::bytecode::Bytecode;
        use revm::database::EmptyDB;
        use revm::state::AccountInfo;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Debug)]
        struct TrackingDb {
            inner: CacheDB<EmptyDB>,
            basic_reads: Arc<Mutex<Vec<Address>>>,
        }

        impl DatabaseRef for TrackingDb {
            type Error = core::convert::Infallible;

            fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
                self.basic_reads.lock().unwrap().push(address);
                self.inner.basic_ref(address)
            }

            fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
                self.inner.code_by_hash_ref(code_hash)
            }

            fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
                self.inner.storage_ref(address, index)
            }

            fn block_hash_ref(&self, number: u64) -> Result<B256, Self::Error> {
                self.inner.block_hash_ref(number)
            }
        }

        let api = test_api(ArbitrumHardfork::Osaka);
        let beneficiary = Address::with_last_byte(0xbe);
        let caller = Address::with_last_byte(0xca);
        let contract = Address::with_last_byte(0xc0);
        // Contract: SLOAD(0), ADD(1), DUP1, SSTORE(0), PUSH1 0, MSTORE,
        //           BASEFEE, PUSH1 32, MSTORE, NUMBER, PUSH1 64, MSTORE,
        //           PUSH1 96, PUSH1 0, RETURN
        let bytecode = Bytecode::new_raw(Bytes::from_static(&[
            0x60, 0x00, 0x54, // PUSH1 0; SLOAD
            0x60, 0x01, 0x01, // PUSH1 1; ADD
            0x80, 0x60, 0x00, 0x55, // DUP1; PUSH1 0; SSTORE
            0x60, 0x00, 0x52, // PUSH1 0; MSTORE
            0x48, 0x60, 0x20, 0x52, // BASEFEE; PUSH1 32; MSTORE
            0x43, 0x60, 0x40, 0x52, // NUMBER; PUSH1 64; MSTORE
            0x60, 0x60, 0x60, 0x00, 0xf3, // PUSH1 96; PUSH1 0; RETURN
        ]));

        let mut inner = CacheDB::new(EmptyDB::default());
        inner.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(10_000_000_000_000_000_000u128),
                nonce: 1,
                ..Default::default()
            },
        );
        inner.insert_account_info(
            contract,
            AccountInfo {
                code_hash: bytecode.hash_slow(),
                code: Some(bytecode),
                ..Default::default()
            },
        );

        let block_env = BlockEnv {
            number: U256::from(300_000_000u64),
            beneficiary,
            basefee: 100_000_000,
            gas_limit: 30_000_000,
            ..Default::default()
        };

        let mk_tx = |gas_price: u128, l1_block: u64, gas_limit: u64| {
            ArbitrumTxEnv::new(
                TxEnv {
                    caller,
                    kind: TxKind::Call(contract),
                    gas_limit,
                    gas_price,
                    nonce: 1,
                    ..Default::default()
                },
                ArbitrumTxContext {
                    current_l1_block_number: l1_block,
                    current_arbos_version: 50,
                    ..Default::default()
                },
            )
        };

        let txs = vec![
            mk_tx(0, 21_000_001, 500_000), // unpriced (basefee -> 0), mutates slot 0
            mk_tx(200_000_000, 21_000_002, 500_000), // priced (basefee -> 100_000_000), must NOT see slot 0 mutation!
            mk_tx(200_000_000, 21_000_002, 100),     // invalid intrinsic gas error
            mk_tx(0, 21_000_003, 500_000), // subsequent call after error still works identically
        ];

        let tracking = TrackingDb {
            inner,
            basic_reads: Arc::new(Mutex::new(Vec::new())),
        };

        let expected: Vec<_> = txs
            .iter()
            .cloned()
            .map(|tx| api.transact(&block_env, tracking.clone(), tx))
            .collect();

        tracking.basic_reads.lock().unwrap().clear();
        let actual: Vec<_> = api.with_call_executor(&block_env, tracking.clone(), |exec| {
            txs.into_iter().map(&mut *exec).collect()
        });

        assert_eq!(actual.len(), expected.len());
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a, e);
        }

        let reads = tracking.basic_reads.lock().unwrap();
        assert!(
            !reads.contains(&beneficiary),
            "read-only calls must not load beneficiary from DB, got reads: {reads:?}"
        );
    }
}
