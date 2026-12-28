//! Account-state-only Arbitrum Classic call simulation on `evm2` (`CUSTOM_SPEC_ID = 2`,
//! base spec `SpecId::BERLIN`).

use super::{tx::ArbitrumTxEnvelope, ArbitrumEvmTypes};
use alloy::{
    consensus::TxLegacy,
    primitives::{Address, Bytes, U256},
};
use evm2::{
    bytecode::Bytecode,
    env::TxEnvExt,
    ethereum,
    interpreter::{
        instructions::call_with, op, opcode::OpCode, Gas, GasTracker, Host, InstrStop,
        InterpreterState, MessageKind, Result, StackMut,
    },
    registry::{HandlerError, HandlerResult, TxRequest},
    utils::WordExt,
    Evm, ExecutionError, OpcodeConfig, TxResult, TxResultExt,
};
use evm2_macros::instruction;

/// Internal 0-gas revert opcode used only to short-circuit `DELEGATECALL`/`CALLCODE`
/// to Classic reserved addresses `0x64..=0xc8` without losing parent `return_data`.
pub(crate) const CLASSIC_RESERVED_REVERT_OPCODE: u8 = 0x0c;

#[inline]
pub(crate) fn classic_frame_depth(state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>) -> usize {
    let initial = state.host().initial_call_depth();
    usize::from(state.message().depth.saturating_sub(initial)) + 1
}

#[inline]
fn valid_copy_source(source: U256, len: U256) -> bool {
    let max = U256::from(1u128 << 64);
    len.is_zero() || (source < max && len <= max && source.saturating_add(len) <= max)
}

#[inline]
fn is_reserved_delegate_call(kind: MessageKind, address: Address) -> bool {
    matches!(kind, MessageKind::DelegateCall | MessageKind::CallCode)
        && address >= Address::with_last_byte(0x64)
        && address <= Address::with_last_byte(0xc8)
}

#[instruction(EvmTypes = ArbitrumEvmTypes)]
pub(crate) fn classic_msize(cx: _) -> Result<out> {
    let depth = classic_frame_depth(cx.state);
    cx.state.host().ext_mut().exec.ensure_classic_frame(depth);
    let size = cx.state.host().ext().exec.classic_frame(depth).memory_size;
    *out = U256::from(size.saturating_add(31) & !31);
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn classic_mstore(cx: _, [offset, value]: [Word]) -> Result {
    let offset_usize = offset.to_usize()?;
    cx.state.resize_memory(cx.gas, offset_usize, 32)?;
    cx.state
        .memory()
        .set(offset_usize, &value.to_be_bytes::<32>());
    let depth = classic_frame_depth(cx.state);
    cx.state
        .host()
        .ext_mut()
        .exec
        .classic_memory_write_ensured(depth, offset_usize, 32);
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn classic_mstore8(cx: _, [offset, value]: [Word]) -> Result {
    let offset_usize = offset.to_usize()?;
    cx.state.resize_memory(cx.gas, offset_usize, 1)?;
    cx.state.memory().set(offset_usize, &[value.byte(0)]);
    let depth = classic_frame_depth(cx.state);
    cx.state
        .host()
        .ext_mut()
        .exec
        .classic_memory_write_ensured(depth, offset_usize, 1);
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn classic_calldatacopy(
    cx: _,
    [memory_offset, data_offset, len_word]: [Word],
) -> Result {
    let len = len_word.to_usize()?;
    cx.gas.spend(cx.state.gas_params().copy_cost(len))?;
    if len == 0 {
        return Ok(());
    }
    let dest = memory_offset.to_usize()?;
    cx.state.resize_memory(cx.gas, dest, len)?;
    if !valid_copy_source(*data_offset, *len_word) {
        return Ok(());
    }
    let input = cx.state.input().to_vec();
    cx.state
        .memory()
        .set_data(dest, data_offset.to_usize_saturated(), len, &input);
    let depth = classic_frame_depth(cx.state);
    cx.state
        .host()
        .ext_mut()
        .exec
        .classic_memory_write_ensured(depth, dest, len);
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn classic_codecopy(cx: _, [memory_offset, code_offset, len_word]: [Word]) -> Result {
    let len = len_word.to_usize()?;
    cx.gas.spend(cx.state.gas_params().copy_cost(len))?;
    if len == 0 {
        return Ok(());
    }
    let dest = memory_offset.to_usize()?;
    cx.state.resize_memory(cx.gas, dest, len)?;
    if !valid_copy_source(*code_offset, *len_word) {
        return Ok(());
    }
    let code = cx.state.message().code.original_bytes();
    cx.state
        .memory()
        .set_data(dest, code_offset.to_usize_saturated(), len, &code);
    let depth = classic_frame_depth(cx.state);
    cx.state
        .host()
        .ext_mut()
        .exec
        .classic_memory_write_ensured(depth, dest, len);
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn classic_extcodecopy(
    cx: _,
    [addr, memory_offset, code_offset, len_word]: [Word],
) -> Result {
    let address = addr.to_address();
    let cold_load_gas = cx.state.gas_params().cold_account_additional_cost();
    if !valid_copy_source(*code_offset, *len_word) {
        // Load account first (matching revm's Classic `write_memory` check) to reject
        // ambiguous empty-code accounts before charging bounded destination copy/memory gas.
        let skip_cold = cx.gas.remaining() < cold_load_gas;
        let account = cx
            .state
            .host()
            .load_account(&address, true, skip_cold)
            .map_err(|err| cx.state.fail(err))?;
        if account.is_cold {
            cx.gas.spend(cold_load_gas)?;
        }
        if account.code.is_empty() {
            return Err(cx.state.fail(ExecutionError::Fatal(
                "Arbitrum Classic: EXTCODECOPY with an oversized source on an empty-code account requires Classic account metadata"
                    .into(),
            )));
        }
        let len = len_word.to_usize()?;
        cx.gas.spend(cx.state.gas_params().extcodecopy_cost(len))?;
        if len != 0 {
            let dest = memory_offset.to_usize()?;
            cx.state.resize_memory(cx.gas, dest, len)?;
        }
        return Ok(());
    }

    let len = len_word.to_usize()?;
    cx.gas.spend(cx.state.gas_params().extcodecopy_cost(len))?;
    let dest = if len != 0 {
        let dest = memory_offset.to_usize()?;
        cx.state.resize_memory(cx.gas, dest, len)?;
        dest
    } else {
        0
    };
    let skip_cold = cx.gas.remaining() < cold_load_gas;
    let account = cx
        .state
        .host()
        .load_account(&address, true, skip_cold)
        .map_err(|err| cx.state.fail(err))?;
    if account.is_cold {
        cx.gas.spend(cold_load_gas)?;
    }
    cx.state.memory().set_data(
        dest,
        code_offset.to_usize_saturated(),
        len,
        account.code.original_byte_slice(),
    );
    let depth = classic_frame_depth(cx.state);
    cx.state
        .host()
        .ext_mut()
        .exec
        .classic_memory_write_ensured(depth, dest, len);
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn classic_returndatacopy(
    cx: _,
    [memory_offset, data_offset, len_word]: [Word],
) -> Result {
    let len = len_word.to_usize()?;
    cx.gas.spend(cx.state.gas_params().copy_cost(len))?;
    if len == 0 {
        return Ok(());
    }
    let dest = memory_offset.to_usize()?;
    cx.state.resize_memory(cx.gas, dest, len)?;
    let depth = classic_frame_depth(cx.state);
    cx.state.host().ext_mut().exec.ensure_classic_frame(depth);
    let has_return_data = cx
        .state
        .host()
        .ext()
        .exec
        .classic_frame(depth)
        .has_return_data;
    let effective_offset = if has_return_data {
        *data_offset
    } else {
        U256::ZERO
    };
    if !valid_copy_source(effective_offset, U256::from(len)) {
        return Ok(());
    }
    let return_data = cx.state.return_data().clone();
    cx.state.memory().set_data(
        dest,
        effective_offset.to_usize_saturated(),
        len,
        &return_data,
    );
    cx.state
        .host()
        .ext_mut()
        .exec
        .classic_memory_write_ensured(depth, dest, len);
    Ok(())
}

fn unavailable_inner<const OP: u8>(
    stack: &StackMut<'_>,
    state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
) -> Result {
    let instruction = OpCode::new(OP).expect("valid Classic opcode");
    if stack.len() < usize::from(instruction.inputs())
        || (state.is_static() && matches!(OP, op::CREATE | op::CREATE2 | op::SELFDESTRUCT))
    {
        return Err(InstrStop::Revert);
    }
    Err(state.fail(ExecutionError::Fatal(
        format!("Arbitrum Classic: {instruction} is unavailable in account-state-only simulation")
            .into(),
    )))
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble)]
pub(crate) fn classic_unavailable<const OP: u8>(cx: _) -> Result {
    unavailable_inner::<OP>(&stack, cx.state)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble)]
pub(crate) fn classic_number(cx: _) -> Result {
    let mut stack = stack;
    let Some(number) = cx.state.host().tx_env().ext.classic_l1_block_number else {
        return unavailable_inner::<{ op::NUMBER }>(&stack, cx.state);
    };
    stack.push(U256::from(number))?;
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble)]
pub(crate) fn classic_reserved_revert(cx: _) -> Result {
    let _ = (&stack, &cx);
    Err(InstrStop::Revert)
}

fn classic_call_inner(
    stack: StackMut<'_>,
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
    kind: MessageKind,
) -> Result {
    let has_value = matches!(kind, MessageKind::Call | MessageKind::CallCode);
    let ret_off_idx = if has_value { 5 } else { 4 };
    let ret_len_idx = ret_off_idx + 1;
    let return_offset = stack
        .peek(ret_off_idx)
        .map(|w| w.saturating_to::<usize>())
        .unwrap_or(0);
    let return_len = stack
        .peek(ret_len_idx)
        .map(|w| w.saturating_to::<usize>())
        .unwrap_or(0);

    let parent_depth = classic_frame_depth(state);
    state
        .host()
        .ext_mut()
        .exec
        .ensure_classic_frame(parent_depth);
    state
        .host()
        .ext_mut()
        .exec
        .reset_classic_frame(parent_depth + 1);

    let prev_return_data = state.return_data().clone();
    let preserve_return_data = std::cell::Cell::new(false);

    call_with(
        stack,
        gas,
        state,
        kind,
        |_, state, message| {
            if kind == MessageKind::CallCode && !message.value.is_zero() {
                return Err(state.fail(ExecutionError::Fatal(
                    "Arbitrum Classic: nonzero-value CALLCODE requires Classic account transfer handling"
                        .into(),
                )));
            }
            if is_reserved_delegate_call(kind, message.call_target) {
                preserve_return_data.set(true);
                message.call_target = Address::ZERO;
                message.code =
                    Bytecode::new_legacy(Bytes::from_static(&[CLASSIC_RESERVED_REVERT_OPCODE]));
            }
            Ok(())
        },
        |_, state, message, result| {
            if preserve_return_data.get() {
                return Ok(());
            }
            if result.stop == InstrStop::OutOfFunds {
                let has_code = !message.code.is_empty();
                let builtin = state.host().precompiles().contains(&message.call_target);
                if !has_code && !builtin {
                    return Err(state.fail(ExecutionError::Fatal(
                        "Arbitrum Classic: insufficient-balance CALL to an empty-code account requires Classic account metadata"
                            .into(),
                    )));
                }
                preserve_return_data.set(true);
                return Ok(());
            }
            let exec = &mut state.host().ext_mut().exec;
            exec.ensure_classic_frame(parent_depth);
            exec.classic_frame_mut(parent_depth).has_return_data = true;
            if result.is_success() || result.stop.is_revert() {
                exec.classic_memory_write_ensured(
                    parent_depth,
                    return_offset,
                    return_len.min(result.output.len()),
                );
            }
            Ok(())
        },
    )?;

    if preserve_return_data.get() {
        *state.return_data_mut() = prev_return_data;
    }
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn classic_call(cx: _) -> Result {
    classic_call_inner(stack, cx.gas, cx.state, MessageKind::Call)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn classic_callcode(cx: _) -> Result {
    classic_call_inner(stack, cx.gas, cx.state, MessageKind::CallCode)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn classic_delegatecall(cx: _) -> Result {
    classic_call_inner(stack, cx.gas, cx.state, MessageKind::DelegateCall)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn classic_staticcall(cx: _) -> Result {
    classic_call_inner(stack, cx.gas, cx.state, MessageKind::StaticCall)
}

pub(crate) const fn install_classic_instructions(config: &mut OpcodeConfig<ArbitrumEvmTypes>) {
    config.set_instruction::<classic_number>(op::NUMBER, 2);
    config.set_instruction::<classic_unavailable<{ op::BLOCKHASH }>>(op::BLOCKHASH, 20);
    config.set_instruction::<classic_unavailable<{ op::GASLIMIT }>>(op::GASLIMIT, 2);
    config.set_instruction::<classic_unavailable<{ op::GASPRICE }>>(op::GASPRICE, 2);
    config.set_instruction::<classic_unavailable<{ op::BASEFEE }>>(op::BASEFEE, 2);
    config.set_instruction::<classic_unavailable<{ op::CREATE }>>(op::CREATE, 0);
    config.set_instruction::<classic_unavailable<{ op::CREATE2 }>>(op::CREATE2, 0);
    config.set_instruction::<classic_unavailable<{ op::SELFDESTRUCT }>>(op::SELFDESTRUCT, 0);
    config.set_instruction::<classic_returndatacopy>(op::RETURNDATACOPY, 3);
    config.set_instruction::<classic_msize>(op::MSIZE, 2);
    config.set_instruction::<classic_mstore>(op::MSTORE, config.static_gas(op::MSTORE));
    config.set_instruction::<classic_mstore8>(op::MSTORE8, config.static_gas(op::MSTORE8));
    config.set_instruction::<classic_calldatacopy>(
        op::CALLDATACOPY,
        config.static_gas(op::CALLDATACOPY),
    );
    config.set_instruction::<classic_codecopy>(op::CODECOPY, config.static_gas(op::CODECOPY));
    config.set_instruction::<classic_extcodecopy>(
        op::EXTCODECOPY,
        config.static_gas(op::EXTCODECOPY),
    );
    config.set_instruction::<classic_call>(op::CALL, config.static_gas(op::CALL));
    config.set_instruction::<classic_callcode>(op::CALLCODE, config.static_gas(op::CALLCODE));
    config.set_instruction::<classic_delegatecall>(
        op::DELEGATECALL,
        config.static_gas(op::DELEGATECALL),
    );
    config.set_instruction::<classic_staticcall>(op::STATICCALL, config.static_gas(op::STATICCALL));
    config.set_instruction::<classic_reserved_revert>(CLASSIC_RESERVED_REVERT_OPCODE, 0);
}

/// Validates a Classic transaction without executing user bytecode.
pub fn validate_classic_tx(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    envelope: &ArbitrumTxEnvelope,
    tx: &TxLegacy,
) -> HandlerResult<()> {
    let unsupported = if envelope.context.gas_estimation {
        Some("gas estimation requires AVM gas accounting")
    } else if !tx.to.is_call() || tx.to.to() == Some(&Address::ZERO) {
        Some("only legacy call simulation is supported")
    } else if tx.gas_price != 0 {
        Some("priced simulation requires Classic fee state; omit gasPrice or use zero")
    } else {
        None
    };
    if let Some(reason) = unsupported {
        return Err(HandlerError::Fatal(
            format!("Arbitrum Classic: {reason}").into(),
        ));
    }
    ethereum::validate_chain_id(evm.version(), tx.chain_id, true)?;
    ethereum::validate_tx_gas_limit_cap(evm.version(), tx.gas_limit)?;
    ethereum::validate_block_gas_limit(evm.version(), tx.gas_limit, evm.block().gas_limit)?;
    Ok(())
}

/// Executes a legacy `eth_call` transaction under Arbitrum Classic rules:
/// zero intrinsic gas, no caller nonce bump, no fee deduction, and no beneficiary reward.
pub fn execute_classic_legacy_tx(
    req: TxRequest<'_, '_, ArbitrumEvmTypes, TxLegacy>,
) -> HandlerResult<TxResult<ArbitrumEvmTypes>> {
    let evm = req.host;
    let envelope = req.envelope;
    let caller = req.tx.signer();
    let tx = req.tx.inner();

    evm.ext_mut().reset_for_next_tx();
    validate_classic_tx(evm, envelope, tx)?;

    *evm.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price: U256::ZERO,
        chain_id: U256::from(evm.version().chain_id),
        ext: super::ArbitrumTxEnvExt::from_envelope(envelope),
        ..TxEnvExt::default()
    };

    // Warm sender, recipient, coinbase (if enabled), and precompiles without bumping
    // sender nonce or deducting upfront fees.
    evm.state_mut().prewarm(&caller);
    ethereum::warm_base_accounts(evm, tx.to);
    evm.ext_mut().exec.reset_classic_frame(1);

    let mut tx_gas = GasTracker::new(tx.gas_limit);
    let sender_nonce = evm.state_mut().account(&caller)?.nonce();
    let frame = ethereum::prepare_initial_frame(
        evm,
        caller,
        sender_nonce,
        tx.to,
        &tx.input,
        tx.value,
        &mut tx_gas,
    )?;
    let result = ethereum::execute_initial_frame(evm, frame, &mut tx_gas, tx.gas_limit, 0)?;
    let total_gas_spent = tx
        .gas_limit
        .saturating_sub(result.gas.remaining())
        .saturating_sub(result.gas.reservoir());

    Ok(TxResultExt {
        status: result.is_success(),
        total_gas_spent,
        refunded: 0,
        floor_gas: 0,
        stop: result.stop,
        output: result.output,
        created_address: None,
        ..TxResultExt::default()
    })
}

/// Rejects non-legacy transaction types in Classic simulation with the exact Classic fatal error.
pub fn reject_classic_non_legacy_tx() -> HandlerError {
    HandlerError::Fatal("Arbitrum Classic: only legacy call simulation is supported".into())
}
