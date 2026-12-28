//! `evm2` [`PrecompileProvider`] adapter for Arbitrum Nitro, ApeChain, and Arbitrum Classic.
//!
//! Shares 100% of precompile business logic with `revm` via [`execute_arbitrum_precompile`]
//! and [`execute_classic_precompile`].

use super::ArbitrumEvmTypes;
use crate::arbitrum::precompile::{
    classic_precompile_addresses, execute_arbitrum_precompile, execute_classic_precompile,
    ArbPrecompileError, ArbPrecompileOutput, ArbPrecompileResult, ArbitrumPrecompile,
    ArbitrumPrecompileCall, ArbitrumPrecompileEnv, ClassicCallInput, ARBOS_VERSION_BLS_PRECOMPILES,
    ARBOS_VERSION_NATIVE_TOKEN, ARBOS_VERSION_STYLUS, ARBOS_VERSION_TRANSACTION_FILTERING,
};
use crate::arbitrum::ArbitrumExecutionMode;
use alloy::primitives::{Address, Bytes, U256};
use evm2::{
    evm::{
        precompile::{PrecompileOutput, PrecompileProvider},
        PrewarmSet,
    },
    interpreter::{GasTracker, Message, MessageKind},
    precompiles::{
        modexp, MovePrecompileError, PrecompileError, PrecompileHalt, PrecompileId, PrecompileMap,
        Precompiles, P256VERIFY,
    },
    Evm, SpecId,
};
use std::borrow::Cow;
use std::sync::OnceLock;

/// Returns the discrete precompile warm-address / Ethereum-table band (`0..=5`)
/// for `(is_classic, arbos_version)`.
///
/// Two transactions in the same `(ArbitrumSpecId, precompile_band)` share the
/// exact same [`Precompiles`] table and warm precompile set, enabling O(1)
/// `set_block_and_execution_config_within_spec` reuse without rebuilding the
/// precompile provider.
#[inline]
pub const fn precompile_band(is_classic: bool, arbos_version: u64) -> u8 {
    if is_classic {
        0
    } else if arbos_version >= ARBOS_VERSION_TRANSACTION_FILTERING {
        5
    } else if arbos_version >= ARBOS_VERSION_BLS_PRECOMPILES {
        4
    } else if arbos_version >= ARBOS_VERSION_NATIVE_TOKEN {
        3
    } else if arbos_version >= ARBOS_VERSION_STYLUS {
        2
    } else {
        1
    }
}

fn cancun_with_p256_map() -> &'static PrecompileMap<ArbitrumEvmTypes> {
    static MAP: OnceLock<PrecompileMap<ArbitrumEvmTypes>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = Precompiles::<ArbitrumEvmTypes>::base(SpecId::CANCUN)
            .as_map()
            .clone();
        map.extend([P256VERIFY::<ArbitrumEvmTypes>()]);
        map.shrink_to_fit();
        map
    })
}

fn eth_precompiles(is_classic: bool, arbos_version: u64) -> Precompiles<ArbitrumEvmTypes> {
    if is_classic || arbos_version < ARBOS_VERSION_STYLUS {
        Precompiles::base(SpecId::BERLIN)
    } else if arbos_version < ARBOS_VERSION_BLS_PRECOMPILES {
        Precompiles::new(Cow::Borrowed(cancun_with_p256_map()))
    } else {
        Precompiles::base(SpecId::OSAKA)
    }
}

/// `evm2` precompile provider for Arbitrum Nitro, ApeChain, and Arbitrum Classic.
#[derive(Clone, Debug)]
pub struct ArbitrumEvm2Precompiles {
    base: Precompiles<ArbitrumEvmTypes>,
    env: ArbitrumPrecompileEnv,
}

impl ArbitrumEvm2Precompiles {
    pub fn new(mut env: ArbitrumPrecompileEnv) -> Self {
        let is_classic = env.execution_mode == ArbitrumExecutionMode::Classic;
        if is_classic {
            env.current_arbos_version = 0;
        }
        let base = eth_precompiles(is_classic, env.current_arbos_version);
        Self { base, env }
    }

    #[inline]
    pub fn is_classic(&self) -> bool {
        self.env.execution_mode == ArbitrumExecutionMode::Classic
    }

    #[inline]
    pub fn env(&self) -> &ArbitrumPrecompileEnv {
        &self.env
    }

    /// Builds an effective per-call [`ArbitrumPrecompileEnv`] overlaying dynamic
    /// block/transaction metadata from `evm`.
    fn effective_env(&self, evm: &Evm<'_, ArbitrumEvmTypes>) -> ArbitrumPrecompileEnv {
        let mut env = self.env.clone();
        if !self.is_classic() {
            let live_arbos = evm.ext().exec.current_arbos_version();
            if live_arbos != 0 {
                env.current_arbos_version = live_arbos;
            }
        }
        let tx_ext = &evm.tx_env().ext;
        if tx_ext.current_l1_block_number != 0 {
            env.current_l1_block_number = tx_ext.current_l1_block_number;
        }
        if tx_ext.current_retryable_ticket.is_some() {
            env.current_retryable_ticket = tx_ext.current_retryable_ticket;
        }
        if tx_ext.current_refund_to.is_some() {
            env.current_refund_to = tx_ext.current_refund_to;
        }
        env.ape_yield = evm.ext().exec.ape_yield();
        env
    }
}

fn convert_arb_result(
    gas: &mut GasTracker,
    result: ArbPrecompileResult,
) -> Result<PrecompileOutput, PrecompileError> {
    match result {
        Ok(output) => {
            if gas.spend(output.gas_used).is_err() {
                gas.spend_all();
                return Err(PrecompileError::Halt(PrecompileHalt::OutOfGas));
            }
            if output.reverted {
                Err(PrecompileError::Revert(output.bytes))
            } else {
                Ok(PrecompileOutput::new(output.bytes))
            }
        }
        Err(ArbPrecompileError::Fatal(msg)) => Err(PrecompileError::Fatal(msg.into())),
        Err(ArbPrecompileError::OutOfGas) => {
            gas.spend_all();
            Err(PrecompileError::Halt(PrecompileHalt::OutOfGas))
        }
        Err(ArbPrecompileError::Other(msg)) => {
            gas.spend_all();
            Err(PrecompileError::Halt(PrecompileHalt::Other(msg)))
        }
    }
}

fn convert_evm2_eth_result(
    gas_limit: u64,
    sub_gas: &GasTracker,
    result: Result<PrecompileOutput, PrecompileError>,
) -> ArbPrecompileResult {
    let gas_used = gas_limit.saturating_sub(sub_gas.remaining());
    match result {
        Ok(output) => Ok(ArbPrecompileOutput::new(gas_used, output.into_bytes())),
        Err(PrecompileError::Revert(bytes)) => Ok(ArbPrecompileOutput {
            gas_used,
            bytes,
            reverted: true,
        }),
        Err(PrecompileError::Halt(PrecompileHalt::OutOfGas)) => Err(ArbPrecompileError::OutOfGas),
        Err(PrecompileError::Halt(halt)) => Err(ArbPrecompileError::Other(halt.to_string().into())),
        Err(PrecompileError::Database(err)) => Err(ArbPrecompileError::Fatal(format!("{err:?}"))),
        Err(PrecompileError::Fatal(err)) => Err(ArbPrecompileError::Fatal(err.to_string())),
    }
}

impl PrecompileProvider<ArbitrumEvmTypes> for ArbitrumEvm2Precompiles {
    fn addresses(&self) -> Vec<Address> {
        let mut addrs = PrecompileProvider::<ArbitrumEvmTypes>::addresses(&self.base);
        if self.is_classic() {
            addrs.extend(classic_precompile_addresses());
        } else {
            addrs.extend(
                ArbitrumPrecompile::ALL
                    .into_iter()
                    .filter(|p| p.is_active(self.env.current_arbos_version))
                    .map(ArbitrumPrecompile::address),
            );
        }
        addrs
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.base.warm_addresses(warm);
        if self.is_classic() {
            for addr in classic_precompile_addresses() {
                warm.warm(&addr);
            }
        } else {
            for precompile in ArbitrumPrecompile::ALL {
                if precompile.is_active(self.env.current_arbos_version) {
                    warm.warm(&precompile.address());
                }
            }
        }
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.base.precompile_ids()
    }

    fn contains(&self, address: &Address) -> bool {
        if self.is_classic() {
            return classic_precompile_addresses().any(|a| a == *address)
                || PrecompileProvider::<ArbitrumEvmTypes>::contains(&self.base, address);
        }
        ArbitrumPrecompile::from_address(*address)
            .is_some_and(|p| p.is_active(self.env.current_arbos_version))
            || PrecompileProvider::<ArbitrumEvmTypes>::contains(&self.base, address)
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.base.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, ArbitrumEvmTypes>,
        message: &Message<ArbitrumEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        let rel_depth = usize::from(message.depth.saturating_sub(evm.initial_call_depth())) + 1;
        let callers_caller = evm
            .ext()
            .frame_caller_stack
            .last()
            .copied()
            .unwrap_or(Address::ZERO);
        let prev_call = evm.ext().exec.current_call();
        evm.ext_mut()
            .exec
            .set_current_call(rel_depth, callers_caller);

        let is_static = message.caller_is_static || message.kind == MessageKind::StaticCall;
        let is_delegated_or_callcode = matches!(
            message.kind,
            MessageKind::DelegateCall | MessageKind::CallCode
        );

        let outcome = if self.is_classic() {
            let data = Bytes::copy_from_slice(evm.message_input(message));
            let base = &self.base;
            let arb_res = execute_classic_precompile(
                evm,
                ClassicCallInput {
                    bytecode_address: message.call_target,
                    target_address: message.destination,
                    caller: message.caller,
                    data: data.as_ref(),
                    gas_limit: gas.remaining(),
                    is_static,
                    is_delegated_or_callcode,
                },
                self.env.classic_modexp_upgrades,
                self.env.classic_builtin_upgrades,
                |host, addr, input_bytes, limit| {
                    let mut base_clone = base.clone();
                    let mut sub_gas = GasTracker::new(limit);
                    let mut sub_msg = message.clone();
                    sub_msg.call_target = addr;
                    sub_msg.input = Bytes::copy_from_slice(input_bytes).into();
                    sub_msg.gas_limit = limit;
                    sub_msg.reservoir = 0;
                    let res = PrecompileProvider::<ArbitrumEvmTypes>::execute(
                        &mut base_clone,
                        host,
                        &sub_msg,
                        &mut sub_gas,
                    )?;
                    Some(convert_evm2_eth_result(limit, &sub_gas, res))
                },
                |normalized, limit| {
                    let mut sub_gas = GasTracker::new(limit);
                    modexp::run_berlin(normalized, &mut sub_gas)
                        .map(PrecompileOutput::into_bytes)
                        .map_err(|_| ())
                },
            );
            arb_res.map(|res| convert_arb_result(gas, res))
        } else {
            let env = self.effective_env(evm);
            match ArbitrumPrecompile::from_address(message.call_target)
                .filter(|p| p.is_active(env.current_arbos_version))
            {
                Some(precompile) => {
                    let data = Bytes::copy_from_slice(evm.message_input(message));
                    let value = if message.kind == MessageKind::StaticCall {
                        U256::ZERO
                    } else {
                        message.value
                    };
                    let arb_res = execute_arbitrum_precompile(
                        &env,
                        precompile,
                        evm,
                        ArbitrumPrecompileCall {
                            bytecode_address: message.call_target,
                            target_address: message.destination,
                            caller: message.caller,
                            value,
                            data: data.as_ref(),
                            gas_limit: gas.remaining(),
                            is_static,
                            is_delegated_or_callcode,
                        },
                    );
                    Some(convert_arb_result(gas, arb_res))
                }
                None => self.base.execute(evm, message, gas),
            }
        };

        evm.ext_mut()
            .exec
            .set_current_call(prev_call.depth, prev_call.callers_caller);
        outcome
    }
}
