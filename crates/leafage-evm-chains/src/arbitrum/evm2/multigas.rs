//! ArbOS 60+ multi-dimensional gas accounting and ApeChain lifecycle instruction
//! hooks for `evm2` (`CUSTOM_SPEC_ID = 1`).

use super::ArbitrumEvmTypes;
use crate::arbitrum::evm::{ArbMultiGas, ArbResourceKind};
use alloy::primitives::{Address, Bytes, Log, B256};
use evm2::{
    evm::{AccountFlags, JournalEntry, SStore},
    interpreter::{
        instructions::{call_with, create_with, selfdestruct as stock_selfdestruct, sstore_with},
        op,
        private::{Instruction, InstructionFlags},
        Gas, Host, InstrStop, InterpreterState, MessageKind, Pc, Result, StackMut, Word,
    },
    utils::WordExt,
    version::{GasId, GasParams},
    EvmFeatures, OpcodeConfig,
};
use evm2_macros::instruction;

const SELFDESTRUCT_STORAGE_WRITE_GAS: u64 = 4_900;

/// Computes intrinsic `ArbMultiGas` for an `evm2` transaction.
pub(crate) fn intrinsic_multi_gas(
    is_legacy: bool,
    input: &[u8],
    access_list_accounts: u64,
    access_list_slots: u64,
    authorization_list_len: usize,
    initial_gas: u64,
) -> ArbMultiGas {
    const TX_DATA_ZERO_GAS: u64 = 4;
    const TX_DATA_NON_ZERO_GAS: u64 = 16;
    const ACCESS_LIST_ADDRESS_GAS: u64 = 2_400;
    const ACCESS_LIST_STORAGE_GAS: u64 = 1_900;
    const AUTHORIZATION_GAS: u64 = 25_000;

    let mut gas = ArbMultiGas::default();
    let zero_bytes = input.iter().filter(|&&b| b == 0).count() as u64;
    let non_zero_bytes = (input.len() as u64).saturating_sub(zero_bytes);
    gas.record(
        ArbResourceKind::L2Calldata,
        zero_bytes
            .saturating_mul(TX_DATA_ZERO_GAS)
            .saturating_add(non_zero_bytes.saturating_mul(TX_DATA_NON_ZERO_GAS)),
    );

    if !is_legacy {
        gas.record(
            ArbResourceKind::StorageAccessRead,
            access_list_accounts
                .saturating_mul(ACCESS_LIST_ADDRESS_GAS)
                .saturating_add(access_list_slots.saturating_mul(ACCESS_LIST_STORAGE_GAS)),
        );
    }

    gas.record(
        ArbResourceKind::StorageGrowth,
        (authorization_list_len as u64).saturating_mul(AUTHORIZATION_GAS),
    );
    gas.record(
        ArbResourceKind::Computation,
        initial_gas.saturating_sub(gas.total()),
    );
    gas
}

/// Computes `SSTORE` multi-dimensional gas breakdown from `evm2`'s [`GasParams`] and [`SStore`].
pub(crate) fn sstore_multi_gas(gas_params: &GasParams, vals: &SStore) -> ArbMultiGas {
    let mut gas = ArbMultiGas::default();
    if vals.is_cold {
        gas.record(
            ArbResourceKind::StorageAccessRead,
            gas_params.get(GasId::ColdStorageCost),
        );
    }
    if vals.present_value == vals.new_value || vals.original_value != vals.present_value {
        gas.record(
            ArbResourceKind::Computation,
            gas_params.get(GasId::WarmStorageReadCost),
        );
    } else if vals.original_value.is_zero() {
        gas.record(
            ArbResourceKind::StorageGrowth,
            gas_params
                .get(GasId::SstoreSetWithoutLoadCost)
                .saturating_add(gas_params.get(GasId::SstoreStatic)),
        );
    } else {
        gas.record(
            ArbResourceKind::StorageAccessWrite,
            gas_params
                .get(GasId::SstoreResetWithoutColdLoadCost)
                .saturating_add(gas_params.get(GasId::SstoreStatic)),
        );
    }
    gas
}

#[inline]
fn count_warmed_accounts(entries: &[JournalEntry]) -> u64 {
    entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                JournalEntry::AccountChange { previous_flags, .. }
                    if !previous_flags.contains(AccountFlags::WARM)
            )
        })
        .count() as u64
}

fn load_account_metered(
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
    addr: Word,
    load_code: bool,
) -> Result<evm2::evm::AccountLoad> {
    let cold_load_gas = state.gas_params().cold_account_additional_cost();
    let skip_cold_load = gas.remaining() < cold_load_gas;
    let address = addr.to_address();
    let account = state
        .host()
        .load_account(&address, load_code, skip_cold_load)
        .map_err(|err| state.fail(err))?;
    if account.is_cold {
        gas.spend(cold_load_gas)?;
        state
            .host()
            .ext_mut()
            .exec
            .record_multi_gas(ArbResourceKind::StorageAccessRead, cold_load_gas);
    }
    Ok(account)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn metered_balance(cx: _, [addr]: [Word]) -> Result<out> {
    *out = load_account_metered(cx.gas, cx.state, *addr, false)?.balance;
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn metered_extcodesize(cx: _, [addr]: [Word]) -> Result<out> {
    out.write_u64(
        load_account_metered(cx.gas, cx.state, *addr, true)?
            .code
            .len() as u64,
    );
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn metered_extcodehash(cx: _, [addr]: [Word]) -> Result<out> {
    let account = load_account_metered(cx.gas, cx.state, *addr, false)?;
    *out = if account.is_empty {
        Word::ZERO
    } else {
        account.code_hash.into()
    };
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn metered_extcodecopy(
    cx: _,
    [addr, memory_offset, code_offset, len]: [Word],
) -> Result {
    let len = len.to_usize()?;
    let copy_cost = cx.state.gas_params().extcodecopy_cost(len);
    cx.gas.spend(copy_cost)?;
    let memory_offset = if len != 0 {
        let memory_offset = memory_offset.to_usize()?;
        cx.state.resize_memory(cx.gas, memory_offset, len)?;
        memory_offset
    } else {
        0
    };
    let cold_load_gas = cx.state.gas_params().cold_account_additional_cost();
    let skip_cold_load = cx.gas.remaining() < cold_load_gas;
    let address = addr.to_address();
    let account = cx
        .state
        .host()
        .load_account(&address, true, skip_cold_load)
        .map_err(|err| cx.state.fail(err))?;
    if account.is_cold {
        cx.gas.spend(cold_load_gas)?;
    }
    let read_gas = copy_cost.saturating_add(if account.is_cold { cold_load_gas } else { 0 });
    cx.state
        .host()
        .ext_mut()
        .exec
        .record_multi_gas(ArbResourceKind::StorageAccessRead, read_gas);
    cx.state.memory().set_data(
        memory_offset,
        code_offset.to_usize_saturated(),
        len,
        account.code.original_byte_slice(),
    );
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn metered_sload(cx: _, [key]: [Word]) -> Result<out> {
    let additional_cold_cost = cx.state.gas_params().get(GasId::ColdStorageAdditionalCost);
    let skip_cold_load =
        cx.state.feature(EvmFeatures::EIP2929) && cx.gas.remaining() < additional_cold_cost;
    let destination = cx.state.message().destination;
    let load = cx
        .state
        .host()
        .sload(&destination, key, skip_cold_load)
        .map_err(|err| cx.state.fail(err))?;
    if load.is_cold {
        cx.gas.spend(additional_cold_cost)?;
        cx.state
            .host()
            .ext_mut()
            .exec
            .record_multi_gas(ArbResourceKind::StorageAccessRead, additional_cold_cost);
    }
    out.write(load.value);
}

#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn metered_sstore(cx: _, [key, value]: [Word]) -> Result {
    let mut captured: Option<SStore> = None;
    sstore_with(cx.gas, cx.state, key, value, |_, _, _, vals| {
        captured = Some(*vals);
        Ok(())
    })?;
    if let Some(vals) = captured {
        if cx
            .state
            .host()
            .ext()
            .exec
            .multi_gas_arbos_version()
            .is_some()
        {
            let cost = sstore_multi_gas(cx.state.gas_params(), &vals);
            cx.state.host().ext_mut().exec.record_multi_gas_cost(cost);
        }
    }
    Ok(())
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, dynamic_gas)]
pub(crate) fn metered_log<const N: usize>(cx: _) -> Result {
    if cx.state.is_static() {
        return Err(InstrStop::StateChangeDuringStaticCall);
    }
    let mut stack = stack;
    let [offset, len_word] = stack.popn()?;
    let len = len_word.to_usize()?;
    cx.gas.spend(cx.state.gas_params().log_cost(N as u8, len))?;
    let offset = if len == 0 {
        0
    } else {
        let offset = offset.to_usize()?;
        cx.state.resize_memory(cx.gas, offset, len)?;
        offset
    };
    let mut topics = Vec::with_capacity(N);
    for word in stack.popn_dyn(N)? {
        topics.push(B256::from(word));
    }
    let destination = cx.state.message().destination;
    let data = Bytes::copy_from_slice(cx.state.memory().slice(offset, len));
    cx.state
        .host()
        .log(Log::new_unchecked(destination, topics, data));
    if cx
        .state
        .host()
        .ext()
        .exec
        .multi_gas_arbos_version()
        .is_some()
    {
        const LOG_TOPIC_HISTORY_GAS: u64 = 32 * 8;
        const LOG_DATA_GAS: u64 = 8;
        cx.state.host().ext_mut().exec.record_multi_gas(
            ArbResourceKind::HistoryGrowth,
            (N as u64)
                .saturating_mul(LOG_TOPIC_HISTORY_GAS)
                .saturating_add((len as u64).saturating_mul(LOG_DATA_GAS)),
        );
    }
    Ok(())
}

fn metered_call_inner(
    stack: StackMut<'_>,
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
    kind: MessageKind,
    charges_new_account: bool,
) -> Result {
    let journal_start = state.host().state().journal().len();
    call_with(
        stack,
        gas,
        state,
        kind,
        |_, state, message| {
            if state.host().ext().exec.multi_gas_arbos_version().is_none() {
                return Ok(());
            }
            let cold_accounts =
                count_warmed_accounts(&state.host().state().journal()[journal_start..]);
            let cold_additional = state.gas_params().cold_account_additional_cost();
            let warm_read_cost = state.gas_params().get(GasId::WarmStorageReadCost);
            let new_account_cost = state.gas_params().get(GasId::NewAccountCost);

            let mut storage_read = cold_accounts.saturating_mul(cold_additional);
            let mut storage_growth = 0;

            let target = message.call_target;
            let eip7702_enabled = state.feature(EvmFeatures::EIP7702);
            let (is_empty, has_eip7702) = match (|| -> evm2::evm::DbResult<(bool, bool)> {
                let mut acc = state.host().state_mut().account(&target)?;
                let is_empty = acc.get().is_none_or(evm2::AccountInfo::is_empty);
                let has_eip7702 = if eip7702_enabled && !acc.is_empty_code_hash() {
                    acc.load_code()?.eip7702_address().is_some()
                } else {
                    false
                };
                Ok((is_empty, has_eip7702))
            })() {
                Ok(pair) => pair,
                Err(err) => return Err(state.fail(err)),
            };
            if has_eip7702 {
                storage_read = storage_read.saturating_add(warm_read_cost);
            }
            if charges_new_account && !message.value.is_zero() && is_empty {
                storage_growth = new_account_cost;
            }
            let exec = &mut state.host().ext_mut().exec;
            exec.record_multi_gas(ArbResourceKind::StorageAccessRead, storage_read);
            exec.record_multi_gas(ArbResourceKind::StorageGrowth, storage_growth);
            Ok(())
        },
        |_, _, _, _| Ok(()),
    )
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn metered_call(cx: _) -> Result {
    metered_call_inner(stack, cx.gas, cx.state, MessageKind::Call, true)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn metered_callcode(cx: _) -> Result {
    metered_call_inner(stack, cx.gas, cx.state, MessageKind::CallCode, false)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn metered_delegatecall(cx: _) -> Result {
    metered_call_inner(stack, cx.gas, cx.state, MessageKind::DelegateCall, false)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn metered_staticcall(cx: _) -> Result {
    metered_call_inner(stack, cx.gas, cx.state, MessageKind::StaticCall, false)
}

#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn metered_create<const IS_CREATE2: bool>(cx: _) -> Result {
    create_with(
        stack,
        cx.gas,
        cx.state,
        IS_CREATE2,
        |_, _, _| Ok(()),
        |_, state, message, result| {
            if result.is_success() {
                if state.host().ext().exec.multi_gas_arbos_version().is_some() {
                    let deposit_cost = (result.output.len() as u64)
                        .saturating_mul(state.gas_params().get(GasId::CodeDepositCost));
                    state
                        .host()
                        .ext_mut()
                        .exec
                        .record_multi_gas(ArbResourceKind::StorageGrowth, deposit_cost);
                }
                // Empty initcode bypasses `run_interpreter` (so `ArbitrumRunner` /
                // `ArbitrumInspector` never enter an interpreter frame); run `ape_on_create`
                // here when initcode is empty.
                if message.code.is_empty() && state.host().ext().exec.ape_yield() {
                    if let (Some(created), Some(hook)) =
                        (result.created_address, state.host().ext().ape_create_hook)
                    {
                        if let Err(err) = hook(state.host(), created) {
                            return Err(state.fail(err));
                        }
                    }
                }
            }
            Ok(())
        },
    )
}

#[allow(missing_debug_implementations)]
pub(crate) struct MeteredSelfdestruct;

impl Instruction<ArbitrumEvmTypes> for MeteredSelfdestruct {
    const FLAGS: InstructionFlags = InstructionFlags::DYNAMIC_GAS;

    fn execute(
        pc: &mut Pc,
        stack: StackMut<'_>,
        state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
    ) -> Result {
        if state.is_static() {
            return Err(InstrStop::StateChangeDuringStaticCall);
        }
        let Some([target_word]) = stack.peekn::<1>() else {
            return Err(InstrStop::StackUnderflow);
        };
        let target = Address::from_word(target_word.into());
        let destination = state.message().destination;

        // Snapshot pre-selfdestruct MultiGas inputs before stock `selfdestruct` mutates state.
        let multi_gas_inputs = if state.host().ext().exec.multi_gas_arbos_version().is_some() {
            let eip161 = state.feature(EvmFeatures::EIP161);
            let target_was_warm = state.host().state().prewarm_set().is_warm(&target)
                || state
                    .host()
                    .state_mut()
                    .account_with_skip(&target, true)
                    .is_ok();
            let (had_value, target_is_empty) = match (|| -> evm2::evm::DbResult<(bool, bool)> {
                let had_value = !state
                    .host()
                    .state_mut()
                    .account(&destination)?
                    .balance()
                    .is_zero();
                let target_is_empty = if destination == target {
                    false
                } else {
                    state
                        .host()
                        .state_mut()
                        .account_info_untracked(&target)?
                        .is_none_or(|info| info.is_empty())
                };
                Ok((had_value, target_is_empty))
            })() {
                Ok(pair) => pair,
                Err(err) => return Err(state.fail(err)),
            };
            let should_charge_topup = target_is_empty && (!eip161 || had_value);
            Some((!target_was_warm, should_charge_topup))
        } else {
            None
        };

        let result =
            <stock_selfdestruct<ArbitrumEvmTypes> as Instruction<ArbitrumEvmTypes>>::execute(
                pc, stack, state,
            );

        if matches!(result, Err(InstrStop::SelfDestruct)) {
            if let Some((was_cold, should_charge_topup)) = multi_gas_inputs {
                let cold_cost = state
                    .gas_params()
                    .cold_account_additional_cost()
                    .saturating_add(state.gas_params().get(GasId::WarmStorageReadCost));
                let new_account_cost = state.gas_params().get(GasId::NewAccountCost);
                let exec = &mut state.host().ext_mut().exec;
                if was_cold {
                    exec.record_multi_gas(ArbResourceKind::StorageAccessRead, cold_cost);
                }
                exec.record_multi_gas(
                    ArbResourceKind::StorageAccessWrite,
                    SELFDESTRUCT_STORAGE_WRITE_GAS,
                );
                if should_charge_topup {
                    exec.record_multi_gas(ArbResourceKind::StorageGrowth, new_account_cost);
                }
            }
            if state.host().ext().exec.ape_yield() {
                let is_destructed = match state
                    .host()
                    .state_mut()
                    .account(&destination)
                    .map(|acc| acc.is_destructed())
                {
                    Ok(flag) => flag,
                    Err(err) => return Err(state.fail(err)),
                };
                if is_destructed {
                    if let Some(hook) = state.host().ext().ape_selfdestruct_hook {
                        if let Err(err) = hook(state.host(), destination) {
                            return Err(state.fail(err));
                        }
                    }
                }
            }
        }
        result
    }
}

pub(crate) const fn install_metered_instructions(config: &mut OpcodeConfig<ArbitrumEvmTypes>) {
    config.set_instruction::<metered_balance>(op::BALANCE, config.static_gas(op::BALANCE));
    config.set_instruction::<metered_extcodesize>(
        op::EXTCODESIZE,
        config.static_gas(op::EXTCODESIZE),
    );
    config.set_instruction::<metered_extcodehash>(
        op::EXTCODEHASH,
        config.static_gas(op::EXTCODEHASH),
    );
    config.set_instruction::<metered_extcodecopy>(
        op::EXTCODECOPY,
        config.static_gas(op::EXTCODECOPY),
    );
    config.set_instruction::<metered_sload>(op::SLOAD, config.static_gas(op::SLOAD));
    config.set_instruction::<metered_sstore>(op::SSTORE, config.static_gas(op::SSTORE));
    config.set_instruction::<metered_log<0>>(op::LOG0, config.static_gas(op::LOG0));
    config.set_instruction::<metered_log<1>>(op::LOG1, config.static_gas(op::LOG1));
    config.set_instruction::<metered_log<2>>(op::LOG2, config.static_gas(op::LOG2));
    config.set_instruction::<metered_log<3>>(op::LOG3, config.static_gas(op::LOG3));
    config.set_instruction::<metered_log<4>>(op::LOG4, config.static_gas(op::LOG4));
    config.set_instruction::<metered_call>(op::CALL, config.static_gas(op::CALL));
    config.set_instruction::<metered_callcode>(op::CALLCODE, config.static_gas(op::CALLCODE));
    config.set_instruction::<metered_delegatecall>(
        op::DELEGATECALL,
        config.static_gas(op::DELEGATECALL),
    );
    config.set_instruction::<metered_staticcall>(op::STATICCALL, config.static_gas(op::STATICCALL));
    config.set_instruction::<metered_create<false>>(op::CREATE, config.static_gas(op::CREATE));
    config.set_instruction::<metered_create<true>>(op::CREATE2, config.static_gas(op::CREATE2));
    config.set_instruction::<MeteredSelfdestruct>(
        op::SELFDESTRUCT,
        config.static_gas(op::SELFDESTRUCT),
    );
}
