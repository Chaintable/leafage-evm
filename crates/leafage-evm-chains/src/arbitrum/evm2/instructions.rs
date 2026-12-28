//! Nitro base instruction overrides (`CUSTOM_SPEC_ID = 0` and `1`):
//! `GASPRICE`, `BLOCKHASH`, `RETURN` (EIP-3541 Stylus component exception),
//! and `0xef` (`stylus_entry`).

use super::ArbitrumEvmTypes;
use crate::arbitrum::arbos_state::{self, evm2_arbos};
use crate::arbitrum::precompile::BATCH_POSTER_ADDRESS;
use crate::arbitrum::stylus_prefix;
use alloy::primitives::U256;
use evm2::{
    evm::DbResult,
    interpreter::{op, InstrStop},
    utils::WordExt,
    EvmFeatures, OpcodeConfig, SpecId,
};
use evm2_macros::instruction;

/// Nitro `ArbosVersion_3`: first version where `GASPRICE` returns `GetPaidGasPrice`.
const ARBOS_VERSION_PAID_GAS_PRICE: u64 = 3;

/// Stylus entry opcode (`0xef`), active only at `pc == 0` in non-create frames
/// whose bytecode passes `stylus_prefix::is_stylus_deployable`.
pub const STYLUS_ENTRY_OPCODE: u8 = 0xef;

/// Checks Nitro `TxProcessor.CollectTips` without warming `ARBOS_STATE_ADDRESS`.
pub(crate) fn collects_tips(evm: &mut evm2::Evm<'_, ArbitrumEvmTypes>) -> DbResult<bool> {
    let arbos_version = evm.ext().exec.current_arbos_version();
    let beneficiary = evm.block().beneficiary;
    if beneficiary != BATCH_POSTER_ADDRESS {
        return Ok(false);
    }
    let enabled = if arbos_version == 9 {
        true
    } else if arbos_version < 60 {
        false
    } else {
        let slot = arbos_state::slot_at(&[], arbos_state::COLLECT_TIPS_OFFSET);
        !evm.state_mut()
            .storage_slot_untracked(&arbos_state::ARBOS_STATE_ADDRESS, &slot)?
            .is_zero()
    };
    Ok(enabled)
}

#[instruction(EvmTypes = ArbitrumEvmTypes)]
pub(crate) fn nitro_gasprice(cx: _) -> Result<out> {
    let host = cx.state.host();
    let basefee = host.block().basefee.saturating_to::<u128>();
    let arbos_version = host.ext().exec.current_arbos_version();
    let message_gas_price = host.tx_env().ext.nitro_message_gas_price(basefee);

    let price = if arbos_version >= ARBOS_VERSION_PAID_GAS_PRICE {
        let collect_tips = collects_tips(host).map_err(|err| cx.state.fail(err))?;
        if collect_tips {
            message_gas_price
        } else {
            basefee
        }
    } else {
        message_gas_price.min(basefee)
    };
    *out = U256::from(price);
}

#[instruction(EvmTypes = ArbitrumEvmTypes)]
pub(crate) fn nitro_blockhash(cx: _, [number]: [Word]) -> Result<out> {
    let state = cx.state.host().state_mut();
    let upper =
        evm2_arbos::try_blockhashes_l1_block_number(state).map_err(|err| cx.state.fail(err))?;
    let requested = number.saturating_to::<u64>();
    let lower = upper.saturating_sub(256);
    if requested >= lower && requested < upper {
        let hash = evm2_arbos::try_l1_block_hash(cx.state.host().state_mut(), requested)
            .map_err(|err| cx.state.fail(err))?;
        *out = U256::from_be_bytes(hash.0);
    } else {
        *out = U256::ZERO;
    }
}

/// `RETURN` (`0xf3`) with Nitro's EIP-3541 Stylus component exception on `CREATE`/`CREATE2`.
///
/// `EvmFeatures::EIP3541` is cleared on Nitro's `Version` so `Evm::validate_create_output`
/// does not unconditionally reject `0xef`-prefixed Stylus component runtime code; instead,
/// `RETURN` enforces EIP-3541 (post-London) while exempting valid Stylus components.
#[instruction(EvmTypes = ArbitrumEvmTypes, dynamic_gas)]
pub(crate) fn nitro_return(cx: _, [offset, len]: [Word]) -> Result {
    let len = len.to_usize()?;
    let output_range = if len != 0 {
        let offset = offset.to_usize()?;
        let Some(end) = offset.checked_add(len) else {
            return Err(InstrStop::MemoryOOG);
        };
        cx.state.resize_memory(cx.gas, offset, len)?;
        offset as u32..end as u32
    } else {
        0..0
    };

    if len != 0 && cx.state.message().kind.is_create() {
        let spec_id = cx.state.host().config_spec_id().base;
        if spec_id.enables(SpecId::LONDON) {
            if cx.state.feature(EvmFeatures::CODE_SIZE_CHECK)
                && len > cx.state.version().max_code_size
            {
                return Err(InstrStop::CreateContractSizeLimit);
            }
            let starts_with_ef = cx
                .state
                .memory()
                .slice(output_range.start as usize, len)
                .first()
                == Some(&0xef);
            if starts_with_ef {
                let arbos_version = cx.state.host().ext().exec.current_arbos_version();
                let slice = cx.state.memory().slice(output_range.start as usize, len);
                if !stylus_prefix::is_stylus_component(slice, arbos_version) {
                    return Err(InstrStop::CreateContractStartingWithEF);
                }
            }
        }
    }

    cx.state.set_output(output_range);
    Err(InstrStop::Return)
}

/// `0xef` instruction hook: enters Stylus WASM execution when `pc == 0` on a
/// non-create call frame whose bytecode is a deployable Stylus program; halts
/// with `OpcodeNotFound` everywhere else.
#[instruction(EvmTypes = ArbitrumEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn stylus_entry(cx: _) -> Result {
    let _ = &stack;
    if !cx.state.message().kind.is_create() && cx.state.bytecode().pc_offset(*cx.pc) == 0 {
        let arbos_version = cx.state.host().ext().exec.current_arbos_version();
        let is_deployable = stylus_prefix::is_stylus_deployable(
            cx.state.message().code.original_byte_slice(),
            arbos_version,
        );
        if is_deployable {
            if let Some(dispatch) = cx.state.host().ext().stylus_dispatcher {
                return dispatch(cx.gas, cx.state);
            }
        }
    }
    Err(InstrStop::OpcodeNotFound)
}

pub(crate) const fn install_nitro_base_instructions(config: &mut OpcodeConfig<ArbitrumEvmTypes>) {
    config.set_instruction::<nitro_gasprice>(op::GASPRICE, 2);
    config.set_instruction::<nitro_blockhash>(op::BLOCKHASH, 20);
    config.set_instruction::<nitro_return>(op::RETURN, 0);
    config.set_instruction::<stylus_entry>(STYLUS_ENTRY_OPCODE, 0);
}
