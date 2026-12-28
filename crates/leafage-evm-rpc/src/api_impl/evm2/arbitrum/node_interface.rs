//! Virtual `NodeInterface` (`0xc8`) and `NodeInterfaceDebug` (`0xc9`) execution for `evm2`.
//!
//! Reuses all pure ABI decoders, constants, gas formulas, and `BlockIndex` L1/L2 binary
//! search helpers from `crate::api_impl::arbitrum::node_interface`.

use super::evm::ArbitrumEvm2ApiImpl;
use crate::api_impl::arbitrum::node_interface::{
    arbos_child_key, arbos_slot_at, block_l1_num, configured_legacy_zero_base_fee_until,
    configured_nitro_genesis_block_num, copy_gas, decode_node_call, l2_block_range_for_l1,
    latest_l2_block_num, random_gas_for_l1_component, remap_l1_address,
    retryable_info_storage_reads, virtual_call_gas, BlockLookupError, DebugCall,
    INodeInterfaceDebugVirtual, INodeInterfaceVirtual, NodeCall, RetryableRedeemCall,
    CALL_STIPEND_GAS, ESTIMATE_GAS_ERROR_RATIO, L2_BASE_FEE_WEI_OFFSET, L2_PRICING_SUBSPACE,
    MIN_TRANSACTION_GAS, NODE_INTERFACE_GAS_ESTIMATE_COMPONENTS_STORAGE_READS,
    NODE_INTERFACE_GAS_ESTIMATE_L1_COMPONENT_STORAGE_READS, STORAGE_READ_GAS,
};
use crate::api_impl::evm2::core::is_invalid_transaction;
use alloy::consensus::{transaction::Recovered, Transaction as _};
use alloy::primitives::{Address, Bytes, Log, TxKind, B256, U256};
use alloy::sol_types::{SolCall, SolInterface, SolValue};
use evm2::{
    interpreter::InstrStop,
    registry::{HandlerError, HandlerResult},
    Evm, TxResult, TxResultExt,
};
use evm2_inspectors::tracing::{
    types::{CallKind, CallLog, CallTrace, CallTraceNode, TraceMemberOrder},
    TracingInspector,
};
use leafage_evm_chains::arbitrum::{
    arbos_state::{evm2_arbos, ArbPricing, ARBOS_STATE_ADDRESS},
    evm2::{
        tx::{ArbitrumTxEnvelope, RecoveredArbitrumTx},
        ArbitrumEvmTypes,
    },
    precompile::{NODE_INTERFACE_ADDRESS, NODE_INTERFACE_DEBUG_ADDRESS},
    tx::ArbitrumSubmitRetryableTx,
};
use leafage_evm_storage::BlockIndex;

#[derive(Debug)]
pub(super) enum NodeInterfaceAction {
    Return(TxResult<ArbitrumEvmTypes>),
    Replace(RecoveredArbitrumTx),
}

fn virtual_revert() -> TxResult<ArbitrumEvmTypes> {
    TxResultExt {
        status: false,
        stop: InstrStop::Revert,
        ..TxResultExt::default()
    }
}

fn virtual_halt(stop: InstrStop) -> TxResult<ArbitrumEvmTypes> {
    TxResultExt {
        status: false,
        stop,
        ..TxResultExt::default()
    }
}

fn virtual_out_of_gas(arbos_version: u64) -> TxResult<ArbitrumEvmTypes> {
    if arbos_version >= 11 {
        virtual_revert()
    } else {
        virtual_halt(InstrStop::OutOfGas)
    }
}

fn virtual_success(
    tx: &ArbitrumTxEnvelope,
    output: Bytes,
    gas_used: u64,
    arbos_version: u64,
) -> TxResult<ArbitrumEvmTypes> {
    if tx.gas_limit() < gas_used {
        if tx.gas_limit() < gas_used.saturating_sub(copy_gas(output.len())) {
            return virtual_out_of_gas(arbos_version);
        }
        return virtual_revert();
    }
    TxResultExt {
        status: true,
        total_gas_spent: gas_used,
        stop: InstrStop::Return,
        output,
        ..TxResultExt::default()
    }
}

fn block_lookup_result<T>(result: Result<T, BlockLookupError>) -> HandlerResult<Option<T>> {
    match result {
        Ok(val) => Ok(Some(val)),
        Err(BlockLookupError::InvalidInput) => Ok(None),
        Err(BlockLookupError::Backend(msg)) => Err(HandlerError::Fatal(msg.into())),
    }
}

fn update_estimated_gas_range(
    result: &TxResult<ArbitrumEvmTypes>,
    tx_gas_limit: u64,
    highest_gas_limit: &mut u64,
    lowest_gas_limit: &mut u64,
) -> Result<(), InstrStop> {
    if result.is_success() {
        *highest_gas_limit = tx_gas_limit;
        Ok(())
    } else if result.is_revert() {
        *lowest_gas_limit = tx_gas_limit;
        Ok(())
    } else if result.stop.is_out_of_gas() || result.stop == InstrStop::InvalidFEOpcode {
        *lowest_gas_limit = tx_gas_limit;
        Ok(())
    } else {
        Err(result.stop)
    }
}

fn gas_estimate_target_tx(
    source_tx: &RecoveredArbitrumTx,
    to: Address,
    contract_creation: bool,
    data: Bytes,
) -> RecoveredArbitrumTx {
    let caller = source_tx.signer();
    let kind = if contract_creation {
        TxKind::Create
    } else {
        TxKind::Call(to)
    };
    let mut inner = source_tx.inner().as_ethereum().cloned().unwrap_or_else(|| {
        evm2::ethereum::TxEnvelope::Legacy(alloy::consensus::TxLegacy {
            chain_id: source_tx.chain_id(),
            nonce: source_tx.nonce(),
            gas_price: source_tx.max_fee_per_gas(),
            gas_limit: source_tx.gas_limit(),
            to: kind,
            value: source_tx.value(),
            input: data.clone(),
        })
    });
    match &mut inner {
        evm2::ethereum::TxEnvelope::Legacy(t) => {
            t.to = kind;
            t.input = data;
        }
        evm2::ethereum::TxEnvelope::Eip2930(t) => {
            t.to = kind;
            t.input = data;
        }
        evm2::ethereum::TxEnvelope::Eip1559(t) => {
            t.to = kind;
            t.input = data;
        }
        evm2::ethereum::TxEnvelope::Eip4844(t) => match t {
            alloy::consensus::transaction::TxEip4844Variant::TxEip4844(inner_tx) => {
                if let Some(addr) = kind.to() {
                    inner_tx.to = *addr;
                }
                inner_tx.input = data;
            }
            alloy::consensus::transaction::TxEip4844Variant::TxEip4844WithSidecar(inner_tx) => {
                if let Some(addr) = kind.to() {
                    inner_tx.tx.to = *addr;
                }
                inner_tx.tx.input = data;
            }
        },
        evm2::ethereum::TxEnvelope::Eip7702(t) => {
            if let Some(addr) = kind.to() {
                t.to = *addr;
            }
            t.input = data;
        }
    }
    Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(
            inner,
            source_tx.context.clone(),
            source_tx.omit_priority_fee,
        ),
        caller,
    )
}

impl<DB> ArbitrumEvm2ApiImpl<DB>
where
    DB: BlockIndex + Sync + Send + 'static,
{
    fn l2_basefee_from_evm(evm: &mut Evm<'_, ArbitrumEvmTypes>) -> HandlerResult<u64> {
        let l2_pricing_key = arbos_child_key(&[], L2_PRICING_SUBSPACE);
        let slot = arbos_slot_at(&l2_pricing_key, L2_BASE_FEE_WEI_OFFSET);
        Ok(evm
            .state_mut()
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &slot)?
            .wrapping_to::<u64>())
    }

    fn retryable_submission(
        evm: &mut Evm<'_, ArbitrumEvmTypes>,
        source_tx: &RecoveredArbitrumTx,
        call: &RetryableRedeemCall,
    ) -> HandlerResult<ArbitrumSubmitRetryableTx> {
        let block_basefee = evm.block().basefee.saturating_to::<u128>();
        let source_message_gas_price = source_tx.nitro_message_gas_price(block_basefee);
        let l1_base_fee = ArbPricing::read_from_evm2_state(evm.state_mut())?
            .map(|p| p.price_per_unit)
            .unwrap_or_default();
        let max_submission_fee =
            ArbitrumSubmitRetryableTx::submission_fee(call.data.len(), l1_base_fee);
        let retry_to = (call.to != Address::ZERO).then_some(call.to);

        Ok(ArbitrumSubmitRetryableTx {
            chain_id: U256::ZERO,
            request_id: B256::ZERO,
            from: remap_l1_address(call.sender),
            l1_base_fee,
            deposit_value: call.deposit,
            gas_fee_cap: U256::from(source_message_gas_price),
            gas: source_tx.gas_limit(),
            retry_to,
            retry_value: call.l2_call_value,
            beneficiary: call.call_value_refund_address,
            max_submission_fee,
            fee_refund_addr: call.excess_fee_refund_address,
            retry_data: call.data.clone(),
        })
    }

    pub(super) fn node_interface_action(
        &self,
        evm: &mut Evm<'_, ArbitrumEvmTypes>,
        tx: &RecoveredArbitrumTx,
    ) -> HandlerResult<Option<NodeInterfaceAction>> {
        if self.is_classic() || tx.is_submit_retryable() || tx.is_retryable_redeem() {
            return Ok(None);
        }
        let TxKind::Call(to) = tx.kind() else {
            return Ok(None);
        };
        if to != NODE_INTERFACE_ADDRESS && to != NODE_INTERFACE_DEBUG_ADDRESS {
            return Ok(None);
        }
        let arbos_version = evm2_arbos::try_arbos_version(evm.state_mut())?;
        if arbos_version == 0 {
            return Ok(None);
        }

        let revert = || Ok(Some(NodeInterfaceAction::Return(virtual_revert())));
        let method_failure = || {
            let res = if arbos_version >= 11 {
                virtual_revert()
            } else {
                virtual_halt(InstrStop::PrecompileError)
            };
            Ok(Some(NodeInterfaceAction::Return(res)))
        };

        let data = tx.input().as_ref();
        let Some(selector) = data.get(..4).and_then(|bytes| bytes.try_into().ok()) else {
            return revert();
        };
        let is_debug = to == NODE_INTERFACE_DEBUG_ADDRESS;
        let known = if is_debug {
            DebugCall::valid_selector(selector)
        } else {
            NodeCall::valid_selector(selector)
        };
        let payable = !is_debug
            && matches!(
                selector,
                INodeInterfaceVirtual::gasEstimateComponentsCall::SELECTOR
                    | INodeInterfaceVirtual::gasEstimateL1ComponentCall::SELECTOR
            );
        if !known || (!payable && !tx.value().is_zero()) {
            return revert();
        }

        let pure = !is_debug && selector == INodeInterfaceVirtual::nitroGenesisBlockCall::SELECTOR;
        let context_gas = if pure { 0 } else { STORAGE_READ_GAS };
        if tx.gas_limit() < context_gas {
            return Ok(Some(NodeInterfaceAction::Return(virtual_halt(
                InstrStop::OutOfGas,
            ))));
        }
        if tx.gas_limit() < context_gas.saturating_add(copy_gas(data.len() - 4)) {
            return revert();
        }

        if is_debug {
            return match DebugCall::abi_decode(data) {
                Ok(DebugCall::getRetryable(call)) => {
                    if tx.gas_limit() < virtual_call_gas(data, &[], 1) {
                        return Ok(Some(NodeInterfaceAction::Return(virtual_out_of_gas(
                            arbos_version,
                        ))));
                    }
                    let Some(info) = evm2_arbos::read_retryable_info(evm.state_mut(), call.ticket)
                        .map_err(|msg| HandlerError::Fatal(msg.into()))?
                    else {
                        return method_failure();
                    };
                    let ret = INodeInterfaceDebugVirtual::RetryableInfo {
                        timeout: info.timeout,
                        from: info.from,
                        to: info.to.unwrap_or_default(),
                        value: info.value,
                        beneficiary: info.beneficiary,
                        tries: info.tries,
                        data: info.data,
                    };
                    let retryable_data_len = ret.data.len();
                    let output: Bytes = ret.abi_encode().into();
                    let gas_used = virtual_call_gas(
                        data,
                        output.as_ref(),
                        retryable_info_storage_reads(retryable_data_len),
                    );
                    Ok(Some(NodeInterfaceAction::Return(virtual_success(
                        tx.inner(),
                        output,
                        gas_used,
                        arbos_version,
                    ))))
                }
                Err(_) => revert(),
            };
        }

        let Ok(call) = decode_node_call(data) else {
            return revert();
        };

        let (output, gas_used) = match call {
            NodeCall::gasEstimateComponents(call) => {
                if call.to == NODE_INTERFACE_ADDRESS || call.to == NODE_INTERFACE_DEBUG_ADDRESS {
                    return method_failure();
                }
                let mut target_tx =
                    gas_estimate_target_tx(tx, call.to, call.contractCreation, call.data.clone());
                let l2_basefee = Self::l2_basefee_from_evm(evm)?;
                let execution_gas =
                    match self.estimate_node_interface_execution_gas(evm, target_tx.clone()) {
                        Ok(Some(gas)) => gas,
                        Ok(None) => return method_failure(),
                        Err(err) if is_invalid_transaction(&err) => return method_failure(),
                        Err(err) if err.external_ref::<leafage_evm_chains::arbitrum::evm2::ArbitrumInvalidTransaction>().is_some() => {
                            return method_failure();
                        }
                        Err(err) => return Err(err),
                    };
                target_tx.inner_mut().set_gas_limit(execution_gas);
                let pricing = ArbPricing::read_from_evm2_state(evm.state_mut())?;
                let l1_gas = pricing
                    .as_ref()
                    .filter(|_| l2_basefee != 0)
                    .map(|p| p.poster_gas(target_tx.inner(), l2_basefee))
                    .unwrap_or_default();
                let l1_base_fee = pricing
                    .as_ref()
                    .map(|p| p.price_per_unit)
                    .unwrap_or_default();
                let output: Bytes = (execution_gas, l1_gas, U256::from(l2_basefee), l1_base_fee)
                    .abi_encode()
                    .into();
                let gas_used = virtual_call_gas(
                    data,
                    output.as_ref(),
                    NODE_INTERFACE_GAS_ESTIMATE_COMPONENTS_STORAGE_READS,
                );
                (output, gas_used)
            }
            NodeCall::gasEstimateL1Component(call) => {
                let mut target_tx =
                    gas_estimate_target_tx(tx, call.to, call.contractCreation, call.data.clone());
                target_tx
                    .inner_mut()
                    .set_gas_limit(random_gas_for_l1_component());
                let l2_basefee = Self::l2_basefee_from_evm(evm)?;
                let pricing = ArbPricing::read_from_evm2_state(evm.state_mut())?;
                let l1_gas = pricing
                    .as_ref()
                    .filter(|_| l2_basefee != 0)
                    .map(|p| p.gas_estimate_l1_component(target_tx.inner(), l2_basefee))
                    .unwrap_or_default();
                let l1_base_fee = pricing
                    .as_ref()
                    .map(|p| p.price_per_unit)
                    .unwrap_or_default();
                let output: Bytes = (l1_gas, U256::from(l2_basefee), l1_base_fee)
                    .abi_encode()
                    .into();
                let gas_used = virtual_call_gas(
                    data,
                    output.as_ref(),
                    NODE_INTERFACE_GAS_ESTIMATE_L1_COMPONENT_STORAGE_READS,
                );
                (output, gas_used)
            }
            NodeCall::nitroGenesisBlock(_) => {
                let output: Bytes = configured_nitro_genesis_block_num(
                    self.evm_cfg.cfg.chain_id,
                    self.evm_cfg.custom_cfg.as_ref(),
                )
                .abi_encode()
                .into();
                let gas_used =
                    copy_gas(data.len().saturating_sub(4)).saturating_add(copy_gas(output.len()));
                (output, gas_used)
            }
            NodeCall::legacyLookupMessageBatchProof(_) => {
                return Err(HandlerError::Fatal(
                    "this node doesnt support classicLookupMessageBatchProof".into(),
                ));
            }
            NodeCall::estimateRetryableTicket(call) => {
                let call = RetryableRedeemCall::from(call);
                let submit_tx = Self::retryable_submission(evm, tx, &call)?;
                let replaced = Recovered::new_unchecked(
                    ArbitrumTxEnvelope::new_submit_retryable(submit_tx, tx.context.clone()),
                    tx.signer(),
                );
                return Ok(Some(NodeInterfaceAction::Replace(replaced)));
            }
            NodeCall::blockL1Num(call) => {
                let Some(l1_block_num) = block_lookup_result(block_l1_num(
                    &self.db,
                    call.l2BlockNum,
                    configured_legacy_zero_base_fee_until(self.evm_cfg.custom_cfg.as_ref()),
                ))?
                else {
                    return method_failure();
                };
                let output: Bytes = l1_block_num.abi_encode().into();
                let gas_used = virtual_call_gas(data, output.as_ref(), 0);
                (output, gas_used)
            }
            NodeCall::l2BlockRangeForL1(call) => {
                let genesis_block_num = configured_nitro_genesis_block_num(
                    self.evm_cfg.cfg.chain_id,
                    self.evm_cfg.custom_cfg.as_ref(),
                );
                let legacy_zero_base_fee_until =
                    configured_legacy_zero_base_fee_until(self.evm_cfg.custom_cfg.as_ref());
                let Some(range) = block_lookup_result(latest_l2_block_num(&self.db).and_then(
                    |current_block_num| {
                        l2_block_range_for_l1(
                            &self.db,
                            genesis_block_num,
                            current_block_num,
                            call.blockNum,
                            legacy_zero_base_fee_until,
                        )
                    },
                ))?
                else {
                    return method_failure();
                };
                let output: Bytes = range.abi_encode().into();
                let gas_used = virtual_call_gas(data, output.as_ref(), 0);
                (output, gas_used)
            }
            NodeCall::getL1Confirmations(_) => {
                return Err(HandlerError::Fatal(
                    "NodeInterface.getL1Confirmations requires node backend context".into(),
                ));
            }
            NodeCall::constructOutboxProof(_) => {
                return Err(HandlerError::Fatal(
                    "NodeInterface.constructOutboxProof requires node backend context".into(),
                ));
            }
            NodeCall::findBatchContainingBlock(_) => {
                return Err(HandlerError::Fatal(
                    "NodeInterface.findBatchContainingBlock requires node backend context".into(),
                ));
            }
        };

        Ok(Some(NodeInterfaceAction::Return(virtual_success(
            tx.inner(),
            output,
            gas_used,
            arbos_version,
        ))))
    }

    fn estimate_node_interface_execution_gas(
        &self,
        evm: &mut Evm<'_, ArbitrumEvmTypes>,
        mut tx: RecoveredArbitrumTx,
    ) -> HandlerResult<Option<u64>> {
        tx.inner_mut().context.gas_estimation = true;
        let block_gas_limit = evm.block().gas_limit.saturating_to::<u64>();
        let max_gas_limit = self
            .evm_cfg
            .cfg
            .tx_gas_limit_cap
            .filter(|&cap| cap != 0)
            .map_or(block_gas_limit, |cap| cap.min(block_gas_limit));
        let mut highest_gas_limit = max_gas_limit;

        if tx.input().is_empty() {
            if let TxKind::Call(to) = tx.kind() {
                let no_code_callee = evm
                    .read_account_info(&to)?
                    .is_none_or(|a| a.is_empty_code_hash() || a.code_hash.is_zero());
                if no_code_callee {
                    let mut min_tx = tx.clone();
                    min_tx.inner_mut().set_gas_limit(MIN_TRANSACTION_GAS);
                    match self.transact_arbitrum_read_only(evm, min_tx) {
                        Ok((exec_res, _)) if exec_res.is_success() => {
                            return Ok(Some(MIN_TRANSACTION_GAS));
                        }
                        Ok(_) => {}
                        Err(err)
                            if is_invalid_transaction(&err)
                                || err
                                    .external_ref::<leafage_evm_chains::arbitrum::evm2::ArbitrumInvalidTransaction>()
                                    .is_some() => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }

        if tx.max_fee_per_gas() > 0 {
            let caller_info = evm.read_account_info(&tx.signer())?;
            let balance = caller_info
                .map(|acc| acc.balance)
                .unwrap_or_default()
                .saturating_sub(tx.value());
            let gas_allowance = balance
                .checked_div(U256::from(tx.max_fee_per_gas()))
                .unwrap_or_default()
                .try_into()
                .unwrap_or(u64::MAX);
            highest_gas_limit = highest_gas_limit.min(gas_allowance);
        }
        let gas_limit_cap = highest_gas_limit;

        tx.inner_mut().set_gas_limit(highest_gas_limit);
        let (res, _) = self.transact_arbitrum_read_only(evm, tx.clone())?;
        if !res.is_success() {
            return Ok(None);
        }
        let gas_refund = res.refunded;

        highest_gas_limit = tx.gas_limit();
        let gas_used = res.tx_gas_used();
        let mut lowest_gas_limit = gas_used.saturating_sub(1);
        let optimistic_gas_limit = ((gas_used as u128)
            .saturating_add(gas_refund as u128)
            .saturating_add(CALL_STIPEND_GAS as u128)
            .saturating_mul(64)
            / 63)
            .min(u64::MAX as u128) as u64;

        if optimistic_gas_limit < highest_gas_limit {
            tx.inner_mut().set_gas_limit(optimistic_gas_limit);
            let (res, _) = self.transact_arbitrum_read_only(evm, tx.clone())?;
            if update_estimated_gas_range(
                &res,
                optimistic_gas_limit,
                &mut highest_gas_limit,
                &mut lowest_gas_limit,
            )
            .is_err()
            {
                return Ok(None);
            }
        }

        loop {
            let gas_limit_range = highest_gas_limit.saturating_sub(lowest_gas_limit);
            if gas_limit_range <= 1 {
                break;
            }
            if gas_limit_range as f64 / (highest_gas_limit as f64) < ESTIMATE_GAS_ERROR_RATIO {
                break;
            }

            let mut mid_gas_limit = lowest_gas_limit + (highest_gas_limit - lowest_gas_limit) / 2;
            if mid_gas_limit > lowest_gas_limit.saturating_mul(2) {
                mid_gas_limit = lowest_gas_limit.saturating_mul(2);
            }
            tx.inner_mut().set_gas_limit(mid_gas_limit);
            match self.transact_arbitrum_read_only(evm, tx.clone()) {
                Ok((res, _)) => {
                    if update_estimated_gas_range(
                        &res,
                        mid_gas_limit,
                        &mut highest_gas_limit,
                        &mut lowest_gas_limit,
                    )
                    .is_err()
                    {
                        return Ok(None);
                    }
                }
                Err(err) => match err {
                    HandlerError::GasLimitMoreThanBlock { .. }
                    | HandlerError::TxGasLimitGreaterThanCap { .. } => {
                        highest_gas_limit = mid_gas_limit;
                    }
                    HandlerError::IntrinsicGasTooLow { .. }
                    | HandlerError::GasLimitBelowFloor { .. }
                    | HandlerError::IntrinsicGasGreaterThanCap { .. } => {
                        lowest_gas_limit = mid_gas_limit;
                    }
                    err => return Err(err),
                },
            }
        }

        let buffer = self.evm_cfg.estimate_gas_buffer;
        if buffer > 100 {
            let buffered = (highest_gas_limit as u128 * buffer as u128) / 100;
            Ok(Some(
                (buffered.min(u64::MAX as u128) as u64).min(gas_limit_cap),
            ))
        } else {
            Ok(Some(highest_gas_limit))
        }
    }

    pub(super) fn record_virtual_trace(
        inspector: &mut TracingInspector,
        tx: &RecoveredArbitrumTx,
        result: &TxResult<ArbitrumEvmTypes>,
        root_logs: &[Log],
    ) {
        let (success, status, output, gas_used) = if result.is_success() {
            (
                true,
                Some(InstrStop::Return),
                result.output.clone(),
                result.total_gas_spent,
            )
        } else if result.is_revert() {
            (
                false,
                Some(InstrStop::Revert),
                result.output.clone(),
                result.total_gas_spent,
            )
        } else {
            (
                false,
                Some(InstrStop::FatalExternalError),
                Bytes::new(),
                result.total_gas_spent,
            )
        };

        let (address, kind) = match tx.kind() {
            TxKind::Call(to) => (to, CallKind::Call),
            TxKind::Create => (Address::ZERO, CallKind::Create),
        };
        let nodes = inspector.traces_mut().nodes_mut();
        let mut root = CallTraceNode {
            idx: 0,
            trace: CallTrace {
                depth: 0,
                success,
                caller: tx.signer(),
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
