//! Pre-Bedrock OP Mainnet (`l2geth` OVM 2.0) `evm2` instruction table and
//! `OVM_DeployerWhitelist` enforcement (`< 3,950,000` Istanbul).

use super::OpEvmTypes;
use crate::op::legacy::{
    deployer_allowed, not_whitelisted_output, COLD_ACCOUNT_ACCESS_COST, COLD_SLOAD_COST,
    OVM_DEPLOYER_WHITELIST, SELFDESTRUCT_BASE_COST,
};
use alloy::primitives::{Address, Bytes, TxKind, U256};
use evm2::{
    ethereum,
    evm::{DbResult, State},
    interpreter::{instructions::create_with, op, InstrStop},
    registry::HandlerResult,
    utils::WordExt,
    version::GasId,
    Evm, OpcodeConfig, TxResult, TxResultExt,
};
use evm2_macros::instruction;

/// Checks `OVM_DeployerWhitelist` (`0x4200...0002`) through overlay-aware untracked reads.
///
/// Mirrors `l2geth` `EVM.AddressWhitelisted` and `revm`'s `op::legacy`:
/// - When `require_account` is `true` (nested `CREATE`/`CREATE2`), an absent whitelist
///   account ignores any stale backend storage slots (`owner == 0`), matching `revm`'s
///   journaled `load_account_info` + `sload`.
/// - When `require_account` is `false` (top-level `TxKind::Create`), reads storage directly,
///   matching `revm`'s `deployer_allowed_ref`.
pub fn deployer_allowed_evm2(
    state: &mut State<'_>,
    deployer: Address,
    require_account: bool,
) -> DbResult<bool> {
    if require_account
        && state
            .account_info_untracked(&OVM_DEPLOYER_WHITELIST)?
            .is_none()
    {
        return Ok(true);
    }
    let mut db_err = None;
    let allowed = deployer_allowed(
        |key| match state.storage_slot_untracked(&OVM_DEPLOYER_WHITELIST, &key) {
            Ok(val) => Some(val),
            Err(err) => {
                db_err = Some(err);
                None
            }
        },
        deployer,
    );
    match db_err {
        Some(err) => Err(err),
        None => Ok(allowed.unwrap_or(false)),
    }
}

/// Top-level `TxKind::Create` whitelist check for OP Mainnet pre-Bedrock Istanbul (`< 3,950,000`).
///
/// Executed **before** ordinary transaction validation, fee charging, nonce increment, or
/// entering any frame:
/// - If `caller` is rejected and `gas_limit >= intrinsic`, returns `Revert` spending only
///   `intrinsic` gas with `not_whitelisted_output(caller)` and leaves any installed
///   `TracingInspector` untouched (matching `api_impl/op/legacy.rs`).
/// - If `gas_limit < intrinsic`, returns `Ok(None)` so standard validation reports
///   `IntrinsicGasTooLow`.
pub fn check_top_level_legacy_whitelist(
    evm: &mut Evm<'_, OpEvmTypes>,
    caller: Address,
    to: TxKind,
    input: &Bytes,
    gas_limit: u64,
) -> HandlerResult<Option<TxResult<OpEvmTypes>>> {
    if !to.is_create() {
        return Ok(None);
    }
    if deployer_allowed_evm2(evm.state_mut(), caller, false)? {
        return Ok(None);
    }
    let (intrinsic, _) =
        ethereum::intrinsic_and_floor_gas(evm.version(), caller, to, input, 0, 0, U256::ZERO);
    if gas_limit < intrinsic {
        return Ok(None);
    }
    Ok(Some(TxResultExt {
        status: false,
        stop: InstrStop::Revert,
        total_gas_spent: intrinsic,
        output: not_whitelisted_output(caller),
        ..Default::default()
    }))
}

/// `CREATE` / `CREATE2` behind `OVM_DeployerWhitelist` on pre-Bedrock Istanbul blocks.
///
/// When `deployer` is whitelisted (or whitelist `owner == 0`), delegates to `evm2`'s standard
/// [`create_with`]. When rejected, charges the opcode's own gas (memory expansion + `CREATE` /
/// `CREATE2` hashing), creates no child frame, increments no nonce, sets `return_data` to
/// `not_whitelisted_output(deployer)`, and pushes `0`.
#[instruction(EvmTypes = OpEvmTypes, no_stack_preamble, hooked)]
pub fn create_whitelisted<const IS_CREATE2: bool>(cx: _) -> Result {
    let mut stack = stack;
    let deployer = cx.state.message().destination;
    let allowed = deployer_allowed_evm2(cx.state.host().state_mut(), deployer, true)
        .map_err(|err| cx.state.fail(err))?;
    if allowed {
        return create_with(
            stack,
            cx.gas,
            cx.state,
            IS_CREATE2,
            |_, _, _| Ok(()),
            |_, _, _, _| Ok(()),
        );
    }

    if cx.state.is_static() {
        return Err(InstrStop::StateChangeDuringStaticCall);
    }
    let [_value, code_offset, len] = stack.popn::<3>()?;
    let len = len.to_usize()?;
    if len != 0 {
        let code_offset = code_offset.to_usize()?;
        cx.state.resize_memory(cx.gas, code_offset, len)?;
    }
    if IS_CREATE2 {
        let _salt = stack.pop()?;
        cx.gas.spend(cx.state.gas_params().create2_cost(len))?;
    } else {
        cx.gas.spend(cx.state.gas_params().get(GasId::Create))?;
    }
    *cx.state.return_data_mut() = not_whitelisted_output(deployer);
    stack.push_u64(0)?;
    Ok(())
}

/// Installs `l2geth` `enableMinimal2929` cold static costs and `create_whitelisted`
/// onto `SpecId::ISTANBUL`'s base opcode table.
pub const fn install_legacy_istanbul_instructions(config: &mut OpcodeConfig<OpEvmTypes>) {
    config.set_static_gas(op::SLOAD, COLD_SLOAD_COST);
    config.set_static_gas(op::BALANCE, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::EXTCODESIZE, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::EXTCODECOPY, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::EXTCODEHASH, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::CALL, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::CALLCODE, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::DELEGATECALL, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(op::STATICCALL, COLD_ACCOUNT_ACCESS_COST);
    config.set_static_gas(
        op::SELFDESTRUCT,
        SELFDESTRUCT_BASE_COST + COLD_ACCOUNT_ACCESS_COST,
    );

    let create_gas = config.static_gas(op::CREATE);
    let create2_gas = config.static_gas(op::CREATE2);
    config.set_instruction::<create_whitelisted<false>>(op::CREATE, create_gas);
    config.set_instruction::<create_whitelisted<true>>(op::CREATE2, create2_gas);
}
