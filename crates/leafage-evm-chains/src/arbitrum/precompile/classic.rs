//! Classic builtin dispatch, deliberately separate from Nitro ArbOS storage.
mod abi;
mod builtins;
mod modexp;
mod pairing;

use self::abi::sys;
use self::builtins::encode;
use super::result::{PrecompileError, PrecompileOutput, PrecompileResult};
use super::util::to_interpreter_result;
use super::{ArbitrumContext, EthPrecompiles, PrecompileProvider};
use crate::arbitrum::config::{ClassicBuiltinUpgrades, ClassicModexpUpgrades};
use crate::arbitrum::host::ArbHost;
use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use revm::context::{ContextTr, LocalContextTr};
use revm::interpreter::{CallInput, CallInputs, CallScheme, InstructionResult, InterpreterResult};
use revm::{Database, DatabaseRef};

#[derive(Clone, Copy)]
pub(crate) struct ClassicCallInput<'a> {
    pub bytecode_address: Address,
    pub target_address: Address,
    pub caller: Address,
    pub data: &'a [u8],
    pub gas_limit: u64,
    pub is_static: bool,
    pub is_delegated_or_callcode: bool,
}

// Classic ArbOwner is 0x6b (not Nitro's 0x70). ArbInfo at 0x65 is an
// ordinary EVM contract, whose historical code must run from the database.
// Nitro-only 0x70+ must also remain ordinary accounts.
pub(crate) fn addresses() -> impl Iterator<Item = Address> {
    [
        0x64, 0x66, 0x67, 0x68, 0x69, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0xc8,
    ]
    .into_iter()
    .map(Address::with_last_byte)
}

pub(crate) fn execute<H: ArbHost>(
    host: &mut H,
    call: ClassicCallInput<'_>,
    modexp_upgrades: Option<ClassicModexpUpgrades>,
    builtin_upgrades: Option<ClassicBuiltinUpgrades>,
    run_berlin_eth: impl FnOnce(&mut H, Address, &[u8], u64) -> Option<PrecompileResult>,
    berlin_modexp: impl FnOnce(&[u8], u64) -> Result<Bytes, ()>,
) -> Option<PrecompileResult> {
    let address = call.bytecode_address;
    if !addresses().any(|a| a == address) {
        return execute_eth(host, call, modexp_upgrades, run_berlin_eth, berlin_modexp);
    }
    let unsupported = || {
        format!(
            "Arbitrum Classic: builtin {address} requires unavailable Classic ArbOS state or call context"
        )
    };
    if call.target_address != address || call.is_delegated_or_callcode {
        return Some(Err(PrecompileError::Fatal(unsupported())));
    }
    let data = call.data;
    let builtin_upgrades =
        builtin_upgrades.or_else(|| ClassicBuiltinUpgrades::for_chain_id(host.chain_id()));
    if builtin_upgrades.is_some_and(|u| {
        [
            u.arbos_34_block,
            u.arbos_39_block,
            u.arbos_42_block,
            u.arbos_54_block,
        ]
        .windows(2)
        .any(|w| w[0] > w[1])
    }) {
        return Some(Err(PrecompileError::Fatal(
            "Arbitrum Classic: invalid classic_builtin_upgrades order".into(),
        )));
    }
    let number = historical_block_number(host);
    let rules = builtin_upgrades.map(|u| builtins::Rules {
        arbos34: number >= U256::from(u.arbos_34_block),
        arbos39: number >= U256::from(u.arbos_39_block),
        arbos42: number >= U256::from(u.arbos_42_block),
        arbos54: number >= U256::from(u.arbos_54_block),
    });
    let finish_zero_gas = |output: Option<Bytes>| -> Option<PrecompileResult> {
        Some(Ok(match output {
            Some(bytes) => PrecompileOutput::new(0, bytes),
            None => PrecompileOutput::new_reverted(0, Bytes::new()),
        }))
    };
    if address != Address::with_last_byte(0x64) {
        let output = match builtins::run(
            call.bytecode_address,
            call.caller,
            call.is_static,
            data,
            host.chain().current_call().depth,
            rules,
        ) {
            Ok(bytes) => Some(bytes),
            Err(builtins::Error::Revert) => None,
            Err(builtins::Error::Unavailable) => {
                return Some(Err(PrecompileError::Fatal(unsupported())));
            }
        };
        return finish_zero_gas(output);
    }
    let revert = || finish_zero_gas(None);
    let Some(selector) = data.get(..4).and_then(|s| <[u8; 4]>::try_from(s).ok()) else {
        return revert();
    };
    let fixed = |value| if data.len() == 4 { Some(value) } else { None };
    let value = match selector {
        sys::arbBlockNumberCall::SELECTOR => {
            let Some(block_num) = host.chain().current_l2_block_number() else {
                return Some(Err(PrecompileError::Fatal(unsupported())));
            };
            fixed(encode::<sys::arbBlockNumberCall>(&block_num))
        }
        sys::arbChainIDCall::SELECTOR => {
            fixed(encode::<sys::arbChainIDCall>(&U256::from(host.chain_id())))
        }
        sys::isTopLevelCallCall::SELECTOR => fixed(encode::<sys::isTopLevelCallCall>(
            &(host.chain().current_call().depth == 2),
        )),
        sys::getTransactionCountCall::SELECTOR => {
            if data.len() != 36 {
                return revert();
            }
            let Ok(decoded) = sys::getTransactionCountCall::abi_decode(data) else {
                return revert();
            };
            let nonce = match host.account_nonce(decoded.account) {
                Ok(nonce) => nonce,
                Err(e) => return Some(Err(PrecompileError::Fatal(format!("{e:?}")))),
            };
            Some(encode::<sys::getTransactionCountCall>(&U256::from(nonce)))
        }
        sys::getStorageAtCall::SELECTOR => {
            if !call.caller.is_zero() {
                return revert();
            }
            // Mini zero-pads truncated words and ignores trailing calldata.
            let mut padded = [0; 68];
            let len = data.len().min(padded.len());
            padded[..len].copy_from_slice(&data[..len]);
            let Ok(decoded) = sys::getStorageAtCall::abi_decode(&padded) else {
                return revert();
            };
            let word = match host.sload(decoded.account, decoded.index) {
                Ok(word) => word,
                Err(e) => return Some(Err(PrecompileError::Fatal(format!("{e:?}")))),
            };
            Some(encode::<sys::getStorageAtCall>(&word))
        }
        // Caller aliasing and version depend on historical private state. A
        // fatal error cannot be swallowed by a Solidity low-level CALL.
        sys::arbOSVersionCall::SELECTOR
        | sys::wasMyCallersAddressAliasedCall::SELECTOR
        | sys::myCallersAddressWithoutAliasingCall::SELECTOR
        | sys::getStorageGasAvailableCall::SELECTOR => {
            if data.len() != 4 {
                return revert();
            }
            return Some(Err(PrecompileError::Fatal(unsupported())));
        }
        sys::mapL1SenderContractAddressToL2AliasCall::SELECTOR => {
            if data.len() != 68 {
                return revert();
            }
            return Some(Err(PrecompileError::Fatal(unsupported())));
        }
        sys::withdrawEthCall::SELECTOR => {
            if call.is_static || data.len() != 36 {
                return revert();
            }
            return Some(Err(PrecompileError::Fatal(unsupported())));
        }
        sys::sendTxToL1Call::SELECTOR => {
            if call.is_static
                || (rules.is_some_and(|r| r.arbos42)
                    && !builtins::padded_bytes_length(data, 100, 68))
                || (rules.is_some_and(|r| r.arbos54) && builtins::word(data, 36) != U256::from(64))
            {
                return revert();
            }
            return Some(Err(PrecompileError::Fatal(unsupported())));
        }
        // Unknown selectors revert in Classic. Capability probes may catch
        // this revert and continue; only recognized missing-data paths fail.
        _ => return revert(),
    };
    finish_zero_gas(value)
}

fn historical_block_number<H: ArbHost>(host: &H) -> U256 {
    // RPC block overrides must not select a different historical implementation.
    host.classic_block_number()
        .map(U256::from)
        .unwrap_or_else(|| host.block_number())
}

fn execute_eth<H: ArbHost>(
    host: &mut H,
    call: ClassicCallInput<'_>,
    modexp_upgrades: Option<ClassicModexpUpgrades>,
    run_berlin_eth: impl FnOnce(&mut H, Address, &[u8], u64) -> Option<PrecompileResult>,
    berlin_modexp: impl FnOnce(&[u8], u64) -> Result<Bytes, ()>,
) -> Option<PrecompileResult> {
    let address = call.bytecode_address;
    let is_eth = address >= Address::with_last_byte(1) && address <= Address::with_last_byte(9);
    if !is_eth {
        return None;
    }
    let data = call.data;
    let revert_zero_gas = || Some(Ok(PrecompileOutput::new_reverted(0, Bytes::new())));
    let id = address.as_slice()[19];
    let modexp_rules = if id == 5 {
        let Some(upgrades) = modexp_upgrades.or_else(|| {
            (host.chain_id() == 42161).then_some(ClassicModexpUpgrades {
                // Native archive: ArbOS 48 -> 49 at 2_965_603, then
                // ArbOS 49 -> 50 at 3_696_126 (post-block call state).
                exponent_size_block: 2_965_603,
                uint_fast_path_block: 3_696_126,
            })
        }) else {
            return Some(Err(PrecompileError::Fatal(
                "Arbitrum Classic: MODEXP requires classic_modexp_upgrades for this chain"
                    .to_owned(),
            )));
        };
        if upgrades.exponent_size_block > upgrades.uint_fast_path_block {
            return Some(Err(PrecompileError::Fatal(
                "Arbitrum Classic: invalid classic_modexp_upgrades order".to_owned(),
            )));
        }
        let number = historical_block_number(host);
        if number < U256::from(upgrades.exponent_size_block) {
            modexp::Rules::Legacy
        } else if number < U256::from(upgrades.uint_fast_path_block) {
            modexp::Rules::ExponentSize
        } else {
            modexp::Rules::UintFastPath
        }
    } else {
        modexp::Rules::UintFastPath
    };
    // The native Classic AVM has no RIPEMD160F (0x25) or BLAKE2F (0x26),
    // although the Mini source and Rust emulator implement both. Archive
    // calls to these builtins therefore revert, even with valid input.
    if matches!(id, 3 | 9) {
        return revert_zero_gas();
    }
    if id == 1 && data.len() != 128 {
        return revert_zero_gas();
    }
    if id == 8 && data.len() / 192 > 30 {
        return revert_zero_gas();
    }
    let result = if id == 8 {
        Some(pairing::run(data, call.gas_limit))
    } else {
        run_berlin_eth(host, address, data, call.gas_limit)
    };
    result.map(|res| match res {
        Ok(mut output) => {
            if !output.reverted {
                if id == 1 && output.bytes.is_empty() {
                    output.bytes = Bytes::from(vec![0; 32]);
                }
                if id == 5
                    && modexp::adjust_output(
                        data,
                        &mut output.bytes,
                        call.gas_limit,
                        modexp_rules,
                        berlin_modexp,
                    )
                    .is_err()
                {
                    output.reverted = true;
                    output.bytes = Bytes::new();
                }
            }
            Ok(output)
        }
        Err(PrecompileError::Other(_)) => {
            Ok(PrecompileOutput::new_reverted(call.gas_limit, Bytes::new()))
        }
        Err(err) => Err(err),
    })
}

// [evm2-migration] Transitional revm wrapper around shared `execute`.
pub(super) fn run<DB: Database + DatabaseRef>(
    eth: &mut EthPrecompiles,
    ctx: &mut ArbitrumContext<DB>,
    inputs: &CallInputs,
    modexp_upgrades: Option<ClassicModexpUpgrades>,
    builtin_upgrades: Option<ClassicBuiltinUpgrades>,
) -> Result<Option<InterpreterResult>, String> {
    let data = calldata(ctx, inputs);
    let call = ClassicCallInput {
        bytecode_address: inputs.bytecode_address,
        target_address: inputs.target_address,
        caller: inputs.caller,
        data: data.as_ref(),
        gas_limit: inputs.gas_limit,
        is_static: inputs.is_static,
        is_delegated_or_callcode: matches!(
            inputs.scheme,
            CallScheme::DelegateCall | CallScheme::CallCode
        ),
    };
    let Some(result) = execute(
        ctx,
        call,
        modexp_upgrades,
        builtin_upgrades,
        |host, _addr, bytes, gas_limit| {
            let mut normalized = inputs.clone();
            normalized.input = CallInput::Bytes(Bytes::copy_from_slice(bytes));
            normalized.gas_limit = gas_limit;
            match PrecompileProvider::<ArbitrumContext<DB>>::run(eth, host, &normalized) {
                Err(fatal) => Some(Err(PrecompileError::Fatal(fatal))),
                Ok(None) => None,
                Ok(Some(ir)) => {
                    let gas_used = gas_limit.saturating_sub(ir.gas.remaining());
                    Some(match ir.result {
                        InstructionResult::Return => Ok(PrecompileOutput::new(gas_used, ir.output)),
                        InstructionResult::Revert => {
                            Ok(PrecompileOutput::new_reverted(gas_used, ir.output))
                        }
                        InstructionResult::PrecompileOOG | InstructionResult::OutOfGas => {
                            Err(PrecompileError::OutOfGas)
                        }
                        _ => Err(PrecompileError::other("eth precompile error")),
                    })
                }
            }
        },
        |norm, limit| {
            revm::precompile::modexp::berlin_run(norm, limit)
                .map(|out| out.bytes)
                .map_err(|_| ())
        },
    ) else {
        return Ok(None);
    };
    let mut ir = to_interpreter_result(inputs.gas_limit, inputs.reservoir, result)?;
    if ir.result == InstructionResult::PrecompileError {
        ir.result = InstructionResult::Revert;
    }
    Ok(Some(ir))
}

fn calldata<DB: Database>(ctx: &mut ArbitrumContext<DB>, inputs: &CallInputs) -> Bytes {
    match &inputs.input {
        CallInput::Bytes(b) => b.clone(),
        CallInput::SharedBuffer(range) => ctx
            .local_mut()
            .shared_memory_buffer_slice(range.clone())
            .map(|s| Bytes::copy_from_slice(&s))
            .unwrap_or_default(),
    }
}
