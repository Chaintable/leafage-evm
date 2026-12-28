//! `EvmExecutor`, `GasFeeHandler`, `TxSetter`, and `ToJsonRpcError` implementations
//! for Arbitrum Nitro, ApeChain, and Arbitrum Classic on `evm2`.

use super::{
    evm::{
        build_arbitrum_version_and_config, build_precompile_env, prepare_evm_for_tx,
        ArbitrumEvm2ApiImpl,
    },
    node_interface::NodeInterfaceAction,
};
use crate::api_impl::arbitrum::node_interface::{
    configured_legacy_zero_base_fee_until, header_l1_and_arbos_version,
};
use crate::api_impl::evm2::core::{
    ApiCore, Evm, EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx, TxSetter,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use crate::error::rpc_error_with_code;
use alloy::consensus::{transaction::Recovered, Transaction as _};
use alloy::primitives::{Log, U256, U64};
use evm2::{
    config::ExecutionConfig,
    env::BlockEnvExt,
    evm::{precompile::PrecompileProvider, CacheDB, DynDatabase},
    registry::{HandlerResult, TxRegistry},
    TxResult,
};
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::arbitrum::{
    config::ClassicBuiltinUpgrades,
    evm::ArbitrumExecutionContext,
    evm2::{
        arbitrum_tx_registry, ensure_read_only_base_snapshot, new_arbitrum_evm,
        tx::{ArbitrumTxEnvelope, RecoveredArbitrumTx},
        ArbitrumEvm2Precompiles, ArbitrumEvmTypes, ArbitrumInspector, ArbitrumInvalidTransaction,
    },
    precompile::ArbitrumPrecompileEnv,
    tx::{ArbitrumRetryTx, ArbitrumTxContext},
    ArbitrumExecutionMode,
};
use leafage_evm_storage::BlockIndex;
use leafage_evm_types::{BlockInfo, CallRequest, DebankErrorCode};
use std::collections::VecDeque;

impl<DB> ArbitrumEvm2ApiImpl<DB>
where
    DB: BlockIndex + Sync + Send + 'static,
{
    #[inline]
    pub(super) fn is_classic(&self) -> bool {
        self.evm_cfg
            .custom_cfg
            .as_ref()
            .is_some_and(|cfg| cfg.execution_mode == ArbitrumExecutionMode::Classic)
    }

    #[inline]
    pub(super) fn ape_yield(&self) -> bool {
        !self.is_classic()
            && self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .is_some_and(|cfg| cfg.ape_yield)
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

    fn fold_scheduled_retryables<E>(
        context: &ArbitrumTxContext,
        mut root_result: TxResult<ArbitrumEvmTypes>,
        mut scheduled: VecDeque<ArbitrumRetryTx>,
        mut execute: impl FnMut(
            RecoveredArbitrumTx,
        )
            -> Result<(TxResult<ArbitrumEvmTypes>, VecDeque<ArbitrumRetryTx>), E>,
    ) -> Result<(TxResult<ArbitrumEvmTypes>, Vec<Log>), E> {
        if !root_result.is_success() {
            return Ok((root_result, Vec::new()));
        }
        let root_logs = root_result.logs.clone();

        while let Some(retryable) = scheduled.pop_front() {
            let mut retryable_context = context.clone();
            retryable_context.gas_estimation = true;
            let redeem_sender = retryable.from;
            let redeem_tx = Recovered::new_unchecked(
                ArbitrumTxEnvelope::new_retryable_redeem(retryable, retryable_context),
                redeem_sender,
            );
            let (child_res, mut newly_scheduled) = execute(redeem_tx)?;
            scheduled.append(&mut newly_scheduled);

            let child_ok = child_res.is_success();
            root_result.total_gas_spent = child_res.total_gas_spent;
            root_result.state_gas_spent = child_res.state_gas_spent;
            root_result.refunded = child_res.refunded;
            root_result.floor_gas = child_res.floor_gas;
            root_result.logs.extend(child_res.logs);

            if !child_ok {
                root_result.status = false;
                root_result.stop = child_res.stop;
                root_result.output = child_res.output;
                root_result.ext = child_res.ext;
                return Ok((root_result, root_logs));
            }
        }

        Ok((root_result, root_logs))
    }

    fn transact_one_commit<'db>(
        &self,
        evm: &mut evm2::Evm<'db, ArbitrumEvmTypes>,
        tx: RecoveredArbitrumTx,
    ) -> HandlerResult<(TxResult<ArbitrumEvmTypes>, VecDeque<ArbitrumRetryTx>)> {
        let guard = prepare_evm_for_tx(
            &self.evm_cfg.cfg,
            self.evm_cfg.custom_cfg.as_ref(),
            evm,
            tx.inner(),
            false,
        )?;
        let res = guard.evm.transact(&tx)?.commit();
        let scheduled = guard.evm.ext_mut().exec.take_scheduled_retryables();
        Ok((res, scheduled))
    }

    fn inspect_one_commit<'db>(
        &self,
        evm: &mut evm2::Evm<'db, ArbitrumEvmTypes>,
        tx: RecoveredArbitrumTx,
        inspector: &mut ArbitrumInspector<TracingInspector>,
    ) -> HandlerResult<(TxResult<ArbitrumEvmTypes>, VecDeque<ArbitrumRetryTx>)> {
        let guard = prepare_evm_for_tx(
            &self.evm_cfg.cfg,
            self.evm_cfg.custom_cfg.as_ref(),
            evm,
            tx.inner(),
            false,
        )?;
        let res = guard.evm.transact_with_inspector(&tx, inspector)?.commit();
        let scheduled = guard.evm.ext_mut().exec.take_scheduled_retryables();
        Ok((res, scheduled))
    }

    /// Executes `submit` without committing state changes to `evm.overlay_db()`.
    ///
    /// Fast path (99.99% of calls): executes `evm.transact(&submit)` with
    /// `skip_beneficiary_reward = true` and discards the transaction overlay if
    /// no retryables were scheduled.
    ///
    /// Retryable path (`0x69` `SubmitRetryable` or an L2 call that emits `RedeemScheduled`):
    /// builds a scratch `CacheDB<&mut ...>` over `evm.overlay_db_mut()` so root + scheduled
    /// `0x68` redeems see committed state transitions while leaving `evm.overlay_db()` clean
    /// (and warming `evm.overlay_db()`'s read cache!).
    pub(super) fn transact_arbitrum_read_only(
        &self,
        evm: &mut evm2::Evm<'_, ArbitrumEvmTypes>,
        submit: RecoveredArbitrumTx,
    ) -> HandlerResult<(TxResult<ArbitrumEvmTypes>, Vec<Log>)> {
        if !submit.is_submit_retryable() {
            let (root_res, scheduled) = {
                let guard = prepare_evm_for_tx(
                    &self.evm_cfg.cfg,
                    self.evm_cfg.custom_cfg.as_ref(),
                    evm,
                    submit.inner(),
                    true,
                )?;
                let res = guard.evm.transact(&submit)?.discard();
                let scheduled = guard.evm.ext_mut().exec.take_scheduled_retryables();
                (res, scheduled)
            };
            if scheduled.is_empty() {
                return Ok((root_res, Vec::new()));
            }
        }

        // Scratch overlay over `evm.overlay_db_mut()` so committed root state feeds
        // scheduled `0x68` redeem(s) without mutating `evm`'s accepted overlay.
        let l2_block_env = *evm.block();
        let context = submit.context.clone();
        let (spec, config) = self.evm_config(&l2_block_env);
        let precompile_env =
            build_precompile_env(submit.inner(), 0, self.evm_cfg.custom_cfg.as_ref());
        let mut exec = ArbitrumExecutionContext::default();
        exec.set_current_l2_context(l2_block_env.number, l2_block_env.basefee.saturating_to());
        exec.set_ape_yield(self.ape_yield());

        let scratch_db = CacheDB::new(evm.overlay_db_mut());
        let mut scratch_evm = new_arbitrum_evm(
            spec,
            config,
            l2_block_env,
            arbitrum_tx_registry(spec),
            scratch_db,
            ArbitrumEvm2Precompiles::new(precompile_env),
            exec,
        );

        let (root_result, scheduled) = self.transact_one_commit(&mut scratch_evm, submit)?;
        Self::fold_scheduled_retryables(&context, root_result, scheduled, |redeem_tx| {
            self.transact_one_commit(&mut scratch_evm, redeem_tx)
        })
    }

    fn inspect_arbitrum_commit(
        &self,
        evm: &mut evm2::Evm<'_, ArbitrumEvmTypes>,
        submit: RecoveredArbitrumTx,
        inspector: &mut ArbitrumInspector<TracingInspector>,
    ) -> HandlerResult<(TxResult<ArbitrumEvmTypes>, Vec<Log>)> {
        let context = submit.context.clone();
        let (root_result, scheduled) = self.inspect_one_commit(evm, submit, inspector)?;
        Self::fold_scheduled_retryables(&context, root_result, scheduled, |redeem_tx| {
            self.inspect_one_commit(evm, redeem_tx, inspector)
        })
    }
}

impl TxSetter for ArbitrumTxEnvelope {
    #[inline]
    fn set_gas_limit(&mut self, gas_limit: u64) {
        ArbitrumTxEnvelope::set_gas_limit(self, gas_limit);
    }

    #[inline]
    fn set_gas_estimation(&mut self) {
        self.context.gas_estimation = true;
    }
}

impl ToJsonRpcError for ArbitrumInvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        rpc_error_with_code(DebankErrorCode::InvalidParams as i32, self.to_string())
    }
}

impl<DB> GasFeeHandler for ArbitrumEvm2ApiImpl<DB>
where
    DB: BlockIndex + Sync + Send + 'static,
{
    fn consensus_tx_gas_limit_cap(&self, _evm: &Evm<Self>) -> u64 {
        u64::MAX
    }

    fn gas_allowance(
        &self,
        _request: &CallRequest,
        tx: &Recovered<Tx<Self>>,
        evm: &mut Evm<Self>,
    ) -> RpcResult<u64> {
        if tx.is_retryable_redeem() {
            return Ok(u64::MAX);
        }
        let caller = evm.read_account_info(&tx.signer()).map_err(|err| {
            rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, err.to_string())
        })?;
        let balance = caller
            .map(|acc| acc.balance)
            .unwrap_or_default()
            .checked_sub(tx.value())
            .ok_or_else(|| {
                rpc_error_with_code(
                    DebankErrorCode::BalanceExhausted as i32,
                    "Insufficient funds".to_string(),
                )
            })?;
        Ok(balance
            .checked_div(U256::from(tx.max_fee_per_gas()))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(u64::MAX))
    }
}

impl<DB> EvmExecutor for ArbitrumEvm2ApiImpl<DB>
where
    DB: BlockIndex + Sync + Send + 'static,
{
    type Types = ArbitrumEvmTypes;
    type TransactionError = ArbitrumInvalidTransaction;

    fn evm_config(&self, _block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        build_arbitrum_version_and_config(
            &self.evm_cfg.cfg,
            self.evm_cfg.custom_cfg.as_ref(),
            None,
            0,
            false,
        )
    }

    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        arbitrum_tx_registry(spec)
    }

    fn precompiles(&self, _spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        let env = ArbitrumPrecompileEnv {
            execution_mode: self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .map(|c| c.execution_mode)
                .unwrap_or_default(),
            classic_modexp_upgrades: self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .and_then(|c| c.classic_modexp_upgrades),
            classic_builtin_upgrades: self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .and_then(|c| c.classic_builtin_upgrades),
            allow_debug_precompiles: self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .is_some_and(|c| c.allow_debug_precompiles),
            ape_yield: self.ape_yield(),
            current_chain_config: self
                .evm_cfg
                .custom_cfg
                .as_ref()
                .and_then(leafage_evm_chains::arbitrum::ArbitrumEvmConfig::chain_config_bytes),
            ..Default::default()
        };
        Box::new(ArbitrumEvm2Precompiles::new(env))
    }

    fn new_evm(&self, block_env: BlockEnvExt, db: impl DynDatabase + 'static) -> Evm<Self> {
        let (spec, config) = self.evm_config(&block_env);
        let mut exec = ArbitrumExecutionContext::default();
        exec.set_current_l2_context(block_env.number, block_env.basefee.saturating_to());
        exec.set_ape_yield(self.ape_yield());
        new_arbitrum_evm(
            spec,
            config,
            block_env,
            self.tx_registry(spec),
            db,
            ArbitrumEvm2Precompiles::new(ArbitrumPrecompileEnv {
                execution_mode: self
                    .evm_cfg
                    .custom_cfg
                    .as_ref()
                    .map(|c| c.execution_mode)
                    .unwrap_or_default(),
                classic_modexp_upgrades: self
                    .evm_cfg
                    .custom_cfg
                    .as_ref()
                    .and_then(|c| c.classic_modexp_upgrades),
                classic_builtin_upgrades: self
                    .evm_cfg
                    .custom_cfg
                    .as_ref()
                    .and_then(|c| c.classic_builtin_upgrades),
                allow_debug_precompiles: self
                    .evm_cfg
                    .custom_cfg
                    .as_ref()
                    .is_some_and(|c| c.allow_debug_precompiles),
                ape_yield: self.ape_yield(),
                current_chain_config: self
                    .evm_cfg
                    .custom_cfg
                    .as_ref()
                    .and_then(leafage_evm_chains::arbitrum::ArbitrumEvmConfig::chain_config_bytes),
                ..Default::default()
            }),
            exec,
        )
    }

    fn create_txn_env(
        &self,
        block: &BlockInfo,
        request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        let l2_basefee = evm.block().basefee.saturating_to::<u64>();
        let add_posting_gas = !self.is_classic() && l2_basefee != 0 && request.gas.is_none();
        let omit_priority_fee = request.max_priority_fee_per_gas.is_none();

        let base =
            create_mainnet_txn_env(&self.evm_cfg.cfg, request, evm, self.evm_cfg.cfg.chain_id)?;
        let (inner, caller) = base.into_parts();
        let context = self.tx_context_for_block(block);
        let mut envelope = ArbitrumTxEnvelope::new_ethereum(inner, context, omit_priority_fee);

        if add_posting_gas {
            // In `simulateTransactions` / `pre_traceMany`, `prepare_evm_for_tx(..., false)` clears
            // `base_state_snapshot` before each committed tx so the next tx reads fresh ArbOS pricing;
            // in read-only `contractMultiCall`, subcall 1 populates `base_state_snapshot` once and
            // subcalls 2..N reuse it with zero storage lookups.
            let pricing = ensure_read_only_base_snapshot(evm)
                .map_err(|err| {
                    rpc_error_with_code(DebankErrorCode::DataBaseFailed as i32, err.to_string())
                })?
                .pricing;
            if let Some(pricing) = pricing {
                let posting_gas = pricing.rpc_posting_gas(&envelope, l2_basefee);
                envelope.context.rpc_posting_gas = posting_gas;
                let new_limit = envelope.gas_limit().saturating_add(posting_gas);
                envelope.set_gas_limit(new_limit);
            }
        }

        Ok(Recovered::new_unchecked(envelope, caller))
    }

    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        match self.node_interface_action(evm, &tx)? {
            Some(NodeInterfaceAction::Return(res)) => Ok(res),
            Some(NodeInterfaceAction::Replace(submit)) => self
                .transact_arbitrum_read_only(evm, submit)
                .map(|(res, _)| res),
            None => self
                .transact_arbitrum_read_only(evm, tx)
                .map(|(res, _)| res),
        }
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
        let mut inspector = ArbitrumInspector::new(TracingInspector::new(inspector_cfg));
        if let Some(action) = self.node_interface_action(evm, &tx)? {
            let (result, root_logs) = match action {
                NodeInterfaceAction::Return(res) => (res, Vec::new()),
                NodeInterfaceAction::Replace(submit) => {
                    self.inspect_arbitrum_commit(evm, submit, &mut inspector)?
                }
            };
            Self::record_virtual_trace(inspector.inner_mut(), &tx, &result, &root_logs);
            return Ok((result, inspector_collect(inspector.into_inner())));
        }

        let (result, _) = self.inspect_arbitrum_commit(evm, tx, &mut inspector)?;
        Ok((result, inspector_collect(inspector.into_inner())))
    }
}

impl<DB> ApiCore for ArbitrumEvm2ApiImpl<DB> where DB: BlockIndex + Sync + Send + 'static {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::arbitrum::node_interface::{arbos_child_key, arbos_slot_at};
    use crate::api_impl::evm2::core::{call_executor_test::assert_matches_transact, ChainCfg};
    use alloy::primitives::{Address, Bytes, U256};
    use alloy::rpc::types::TransactionRequest;
    use evm2::{evm::InMemoryDB, AccountInfo, EvmFeatures};
    use leafage_evm_chains::arbitrum::{
        arbos_state::ARBOS_STATE_ADDRESS, ArbitrumEvmConfig, ArbitrumHardfork,
    };
    use leafage_evm_types::{Block, BlockId};
    use std::convert::Infallible;

    #[derive(Clone, Copy, Default)]
    struct EmptyBlockDb;

    impl BlockIndex for EmptyBlockDb {
        type Error = Infallible;

        fn get_block_by_id(&self, _block_id: BlockId) -> Result<Option<BlockInfo>, Self::Error> {
            Ok(None)
        }
    }

    fn test_api(custom_cfg: Option<ArbitrumEvmConfig>) -> ArbitrumEvm2ApiImpl<EmptyBlockDb> {
        ArbitrumEvm2ApiImpl::new(
            EmptyBlockDb,
            ChainCfg {
                spec: ArbitrumHardfork::Osaka,
                chain_id: 42161,
                tx_gas_limit_cap: None,
                enabled_features: EvmFeatures::empty(),
                disabled_features: EvmFeatures::empty(),
                max_code_size: None,
                max_initcode_size: None,
                max_blobs_per_tx: None,
            },
            custom_cfg,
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
        )
    }

    #[test]
    fn call_executor_matches_per_call_transact_nitro() {
        let api = test_api(None);
        let block_env = BlockEnvExt {
            basefee: U256::from(3),
            beneficiary: Address::repeat_byte(0xbb),
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        };
        assert_matches_transact(&api, &block_env, |tx| {
            let (inner, signer) = tx.into_parts();
            Recovered::new_unchecked(
                ArbitrumTxEnvelope::new_ethereum(
                    inner,
                    ArbitrumTxContext {
                        current_arbos_version: 51,
                        ..Default::default()
                    },
                    false,
                ),
                signer,
            )
        });
    }

    #[test]
    fn call_executor_matches_per_call_transact_classic() {
        let api = test_api(Some(ArbitrumEvmConfig {
            execution_mode: ArbitrumExecutionMode::Classic,
            ..Default::default()
        }));
        let block_env = BlockEnvExt {
            basefee: U256::ZERO,
            beneficiary: Address::repeat_byte(0xbb),
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        };
        assert_matches_transact(&api, &block_env, |tx| {
            let (mut inner, signer) = tx.into_parts();
            if let evm2::ethereum::TxEnvelope::Legacy(ref mut legacy) = inner {
                // Classic `ContractTransaction` has no nonce check, so keep `gas_price != 0`
                // on the rejected probe (`nonce != 0`) to test rejection isolation on a reused EVM.
                if legacy.nonce == 0 {
                    legacy.gas_price = 0;
                }
            }
            Recovered::new_unchecked(
                ArbitrumTxEnvelope::new_ethereum(
                    inner,
                    ArbitrumTxContext {
                        classic_block_number: Some(1_000_000),
                        ..Default::default()
                    },
                    false,
                ),
                signer,
            )
        });
    }

    #[test]
    fn unpriced_call_restores_block_basefee_for_subsequent_calls() {
        let api = ArbitrumEvm2ApiImpl::new(
            EmptyBlockDb,
            ChainCfg {
                spec: ArbitrumHardfork::Osaka,
                chain_id: 42161,
                tx_gas_limit_cap: None,
                enabled_features: EvmFeatures::empty(),
                disabled_features: EvmFeatures::BALANCE_CHECK
                    | EvmFeatures::NONCE_CHECK
                    | EvmFeatures::BASE_FEE_CHECK
                    | EvmFeatures::BLOCK_GAS_LIMIT_CHECK,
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

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &ARBOS_STATE_ADDRESS,
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        );
        let l1_subspace = arbos_child_key(&[], &[0]);
        let l2_subspace = arbos_child_key(&[], &[1]);
        db.insert_account_storage(
            &ARBOS_STATE_ADDRESS,
            &arbos_slot_at(&[], 0),
            &U256::from(51),
        );
        db.insert_account_storage(
            &ARBOS_STATE_ADDRESS,
            &arbos_slot_at(&l1_subspace, 7),
            &U256::from(300_000_000u64),
        );
        db.insert_account_storage(
            &ARBOS_STATE_ADDRESS,
            &arbos_slot_at(&l2_subspace, 7),
            &U256::from(32_000_000u64),
        );

        let mut block = BlockInfo {
            inner: Block::empty(Default::default()),
            other: Default::default(),
        };
        block.inner.header.inner.number = 100;
        block.inner.header.inner.base_fee_per_gas = Some(100_000_000);
        block.inner.header.inner.gas_limit = 32_000_000;
        block.inner.header.inner.difficulty = U256::ONE;
        block.inner.header.inner.extra_data = leafage_evm_types::Bytes::from(vec![0; 32]);
        let mut mix_hash = [0u8; 32];
        mix_hash[16..24].copy_from_slice(&51u64.to_be_bytes());
        block.inner.header.inner.mix_hash = leafage_evm_types::H256::from(mix_hash);

        let block_env = BlockEnvExt {
            number: U256::from(100),
            basefee: U256::from(100_000_000u64),
            gas_limit: U256::from(32_000_000u64),
            ..Default::default()
        };
        let mut evm = api.new_evm(block_env, db);

        // 1. Explicit gas_price = 0 (unpriced call) temporarily sets `evm.block().basefee = 0` inside execution.
        let unpriced_req = CallRequest {
            inner: TransactionRequest::default()
                .from(Address::repeat_byte(0x11))
                .to(Address::repeat_byte(0x22))
                .gas_price(0),
            other: Default::default(),
        };
        let unpriced_tx = api.create_txn_env(&block, unpriced_req, &mut evm).unwrap();
        let res1 = api.transact(&mut evm, unpriced_tx).unwrap();
        assert!(res1.is_success());

        // `evm.block().basefee` MUST be restored to 100_000_000!
        assert_eq!(evm.block().basefee, U256::from(100_000_000u64));

        // 2. Subsequent EIP-1559 call (without explicit max_fee_per_gas) on the SAME reused `evm`
        //    must still see `evm.block().basefee == 100_000_000` and add L1 posting gas!
        let next_req = CallRequest {
            inner: TransactionRequest::default()
                .from(Address::repeat_byte(0x11))
                .to(Address::repeat_byte(0x22))
                .max_priority_fee_per_gas(0)
                .input(alloy::rpc::types::TransactionInput::new(Bytes::from(vec![
                    0xaa;
                    128
                ]))),
            other: Default::default(),
        };
        let next_tx = api.create_txn_env(&block, next_req, &mut evm).unwrap();
        assert!(
            next_tx.context.rpc_posting_gas > 0,
            "reused EVM must still add L1 posting gas after an unpriced call"
        );
        assert_eq!(next_tx.max_fee_per_gas(), 100_000_000);
    }
}
