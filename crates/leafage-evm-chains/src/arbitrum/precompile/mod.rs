mod abi;
mod address_table;
mod aggregator;
mod ape;
mod arb_bls;
mod arb_info;
mod arb_sys;
mod arbos_acts;
mod arbos_test;
mod chain_config;
mod classic;
mod debug;
mod env;
mod filtered_transactions;
mod function_table;
mod gas_info;
mod native_token_manager;
mod owner;
mod owner_public;
mod registry;
mod result;
mod retryable_tx;
mod state;
mod statistics;
mod stylus_dictionary;
mod stylus_runtime;
mod util;
mod wasm;
mod wasm_cache;

pub(crate) use self::ape::{
    on_create as ape_on_create, on_selfdestruct as ape_on_selfdestruct, on_tx_end as ape_on_tx_end,
};
#[allow(unused_imports)]
pub(crate) use self::classic::{
    addresses as classic_precompile_addresses, execute as execute_classic_precompile,
    ClassicCallInput,
};
use self::env::ArbPrecompileInput;
pub use self::env::ArbitrumPrecompileEnv;
use self::filtered_transactions::ArbFilteredTransactionsManager;
pub(crate) use self::registry::ArbitrumPrecompile;
#[allow(unused_imports)]
pub(crate) use self::result::{
    PrecompileError as ArbPrecompileError, PrecompileOutput as ArbPrecompileOutput,
    PrecompileResult as ArbPrecompileResult,
};
pub use self::retryable_tx::{retryable_redeem_scheduled_log, retryable_ticket_created_log};
pub(crate) use self::stylus_runtime::{
    failed_hostio_response, HostioHandler, NativeAsmCacheKey, StylusCompiler, StylusExecInput,
    StylusOutcome, StylusRuntime,
};
use self::util::{
    charge_precompile_context_gas, copy_gas, decode_revert, empty_revert, to_interpreter_result,
};
pub(crate) use self::wasm::{ArbWasm, PreparedStylusProgram};
use crate::arbitrum::evm::{ArbResourceKind, ArbitrumExecutionContext};
use crate::arbitrum::hardforks::ArbitrumHardfork;
use crate::arbitrum::host::ArbHost;
use crate::arbitrum::precompile::result::{PrecompileError, PrecompileResult};
use crate::arbitrum::tx::ArbitrumTxEnv;
use alloy::primitives::{address, Address, Bytes, U256};
use leafage_evm_types::{BlockEnv, CfgEnv};
use once_cell::race::OnceBox;
use revm::context::LocalContextTr;
use revm::handler::{EthPrecompiles, PrecompileProvider};
use revm::interpreter::{CallInput, CallInputs, CallScheme, InterpreterResult};
use revm::precompile::{secp256r1, Precompiles};
use revm::primitives::{Address as RevmAddress, AddressSet};
use revm::{Context, Journal};
use revm::{Database, DatabaseRef};
use std::boxed::Box;

pub const ARB_SYS_ADDRESS: Address = address!("0000000000000000000000000000000000000064");
pub const ARB_INFO_ADDRESS: Address = address!("0000000000000000000000000000000000000065");
pub const ARB_ADDRESS_TABLE_ADDRESS: Address = address!("0000000000000000000000000000000000000066");
pub const ARB_BLS_ADDRESS: Address = address!("0000000000000000000000000000000000000067");
pub const ARB_FUNCTION_TABLE_ADDRESS: Address =
    address!("0000000000000000000000000000000000000068");
pub const ARBOS_TEST_ADDRESS: Address = address!("0000000000000000000000000000000000000069");
pub const ARB_OWNER_PUBLIC_ADDRESS: Address = address!("000000000000000000000000000000000000006b");
pub const ARB_GAS_INFO_ADDRESS: Address = address!("000000000000000000000000000000000000006c");
pub const ARB_AGGREGATOR_ADDRESS: Address = address!("000000000000000000000000000000000000006d");
pub const ARB_RETRYABLE_TX_ADDRESS: Address = address!("000000000000000000000000000000000000006e");
pub const ARB_STATISTICS_ADDRESS: Address = address!("000000000000000000000000000000000000006f");
pub const ARB_OWNER_ADDRESS: Address = address!("0000000000000000000000000000000000000070");
pub const ARB_WASM_ADDRESS: Address = address!("0000000000000000000000000000000000000071");
pub const ARB_WASM_CACHE_ADDRESS: Address = address!("0000000000000000000000000000000000000072");
pub const ARB_NATIVE_TOKEN_MANAGER_ADDRESS: Address =
    address!("0000000000000000000000000000000000000073");
pub const ARB_FILTERED_TRANSACTIONS_MANAGER_ADDRESS: Address =
    address!("0000000000000000000000000000000000000074");
pub const NODE_INTERFACE_ADDRESS: Address = address!("00000000000000000000000000000000000000c8");
pub const NODE_INTERFACE_DEBUG_ADDRESS: Address =
    address!("00000000000000000000000000000000000000c9");
pub const ARB_DEBUG_ADDRESS: Address = address!("00000000000000000000000000000000000000ff");
pub const ARBOS_ACTS_ADDRESS: Address = address!("00000000000000000000000000000000000a4b05");
pub(crate) const L1_PRICER_FUNDS_POOL_ADDRESS: Address =
    address!("A4B00000000000000000000000000000000000f6");
pub(crate) const BATCH_POSTER_ADDRESS: Address =
    address!("A4B000000000000000000073657175656e636572");

const STORAGE_READ_GAS: u64 = 800;
const BASE_PRECOMPILE_GAS: u64 = 0;
const STORAGE_WRITE_COST: u64 = 20_000;
const STORAGE_WRITE_ZERO_COST: u64 = 5_000;
const ASSUMED_SIMPLE_TX_SIZE: u64 = 140;
const TX_DATA_NON_ZERO_GAS: u64 = 16;
const RETRYABLE_LIFETIME_SECONDS: u64 = 7 * 24 * 60 * 60;
const ADDRESS_ALIAS_OFFSET: U256 =
    alloy::primitives::uint!(0x1111000000000000000000000000000000001111_U256);
const MAX_GET_ALL_MEMBERS: u64 = 65_536;
const GAS_CONSTRAINTS_KEY: &[u8] = &[0];
const MULTI_GAS_CONSTRAINTS_KEY: &[u8] = &[1];
const NUM_RESOURCE_KIND: usize = 9;
const RESOURCE_KIND_SINGLE_DIM: usize = 6;
pub(crate) const ARBOS_VERSION_MULTI_GAS_CONSTRAINTS: u64 = 60;
pub(crate) const ARBOS_VERSION_STYLUS: u64 = 30;
pub(crate) const ARBOS_VERSION_NATIVE_TOKEN: u64 = 41;
pub(crate) const ARBOS_VERSION_BLS_PRECOMPILES: u64 = 50;
pub(crate) const ARBOS_VERSION_TRANSACTION_FILTERING: u64 = 60;

#[derive(Clone, Copy)]
pub(crate) struct ArbitrumPrecompileCall<'a> {
    pub bytecode_address: Address,
    pub target_address: Address,
    pub caller: Address,
    pub value: U256,
    pub data: &'a [u8],
    pub gas_limit: u64,
    pub is_static: bool,
    pub is_delegated_or_callcode: bool,
}

fn run_checked_precompile<H: ArbHost>(
    env: &ArbitrumPrecompileEnv,
    precompile: ArbitrumPrecompile,
    context: &mut H,
    call: ArbitrumPrecompileCall<'_>,
    is_valid_call_context: bool,
) -> PrecompileResult {
    let purity = if matches!(precompile, ArbitrumPrecompile::ArbOwner) {
        None
    } else {
        let Some(purity) = precompile.purity(call.data, context.chain().ape_yield()) else {
            return decode_revert(call.gas_limit, "unknown Arbitrum precompile selector");
        };

        if purity.uses_precompile_context() && !is_valid_call_context {
            return decode_revert(call.gas_limit, "invalid Arbitrum precompile call context");
        }

        if purity.mutates_state() && call.is_static {
            return decode_revert(call.gas_limit, "state-changing staticcall");
        }

        if !call.value.is_zero() && !purity.accepts_value() {
            return decode_revert(call.gas_limit, "non-payable Arbitrum precompile method");
        }

        Some(purity)
    };

    let context_gas = if purity.is_some_and(|purity| purity.uses_precompile_context()) {
        STORAGE_READ_GAS
    } else {
        0
    };
    if context_gas > call.gas_limit {
        return Err(PrecompileError::OutOfGas);
    }
    let precompile_gas_limit = call.gas_limit - context_gas;

    let charge = context.chain().current_poster_charge();
    let current_tx_l1_gas_fees = charge
        .map(|charge| charge.poster_fee)
        .unwrap_or(env.current_tx_l1_gas_fees);
    let current_tx_l1_gas_units = if charge.is_some() {
        0
    } else {
        env.current_tx_l1_gas_units
    };

    let result = precompile.run(ArbPrecompileInput {
        data: call.data,
        gas: precompile_gas_limit,
        caller: call.caller,
        value: call.value,
        is_static: call.is_static,
        is_valid_call_context,
        current_arbos_version: env.current_arbos_version,
        current_tx_l1_gas_fees,
        current_tx_l1_gas_units,
        current_l1_block_number: env.current_l1_block_number,
        current_retryable_ticket: env.current_retryable_ticket,
        current_refund_to: env.current_refund_to,
        allow_debug_precompiles: env.allow_debug_precompiles,
        current_chain_config: env.current_chain_config.as_ref().map(Bytes::as_ref),
        context,
    });

    let args_copy_gas = copy_gas(call.data.len().saturating_sub(4));
    let args_copy_oog = args_copy_gas > precompile_gas_limit;
    if !args_copy_oog && !matches!(precompile, ArbitrumPrecompile::ArbOwner) {
        context
            .chain_mut()
            .record_multi_gas(ArbResourceKind::StorageAccessRead, context_gas);
        context
            .chain_mut()
            .record_multi_gas(ArbResourceKind::L2Calldata, args_copy_gas);
    }

    charge_precompile_context_gas(context_gas, call.gas_limit, result)
}

pub(crate) fn execute_arbitrum_precompile<H: ArbHost>(
    env: &ArbitrumPrecompileEnv,
    precompile: ArbitrumPrecompile,
    context: &mut H,
    call: ArbitrumPrecompileCall<'_>,
) -> PrecompileResult {
    if matches!(precompile, ArbitrumPrecompile::ArbDebug) && !env.allow_debug_precompiles {
        return empty_revert(call.gas_limit, call.gas_limit);
    }

    let is_valid_call_context =
        call.target_address == call.bytecode_address && !call.is_delegated_or_callcode;

    if matches!(
        precompile,
        ArbitrumPrecompile::ArbFilteredTransactionsManager
    ) {
        let multi_gas_before = context.chain().multi_gas();
        match ArbFilteredTransactionsManager::wrapper_access(context, call.gas_limit, call.caller) {
            Ok((caller_is_filterer, wrapper_gas_used)) => {
                let multi_gas_after_wrapper = context.chain().multi_gas();
                let result =
                    run_checked_precompile(env, precompile, context, call, is_valid_call_context);
                let result = ArbFilteredTransactionsManager::finish_free_access_call(
                    call.gas_limit,
                    result,
                    caller_is_filterer,
                    wrapper_gas_used,
                );
                context
                    .chain_mut()
                    .restore_multi_gas(if caller_is_filterer {
                        multi_gas_before
                    } else {
                        multi_gas_after_wrapper
                    });
                result
            }
            Err(PrecompileError::Fatal(err)) => Err(PrecompileError::Fatal(err)),
            Err(_) => empty_revert(call.gas_limit, call.gas_limit),
        }
    } else if matches!(precompile, ArbitrumPrecompile::ArbOwner) {
        let multi_gas_before = context.chain().multi_gas();
        let result = run_checked_precompile(env, precompile, context, call, is_valid_call_context);
        if matches!(&result, Ok(output) if output.gas_used == 0) {
            context.chain_mut().restore_multi_gas(multi_gas_before);
        }
        result
    } else {
        run_checked_precompile(env, precompile, context, call, is_valid_call_context)
    }
}

pub type ArbitrumContext<DB> = Context<
    BlockEnv,
    ArbitrumTxEnv,
    CfgEnv<ArbitrumHardfork>,
    DB,
    Journal<DB>,
    ArbitrumExecutionContext,
>;

#[derive(Clone, Debug)]
pub struct ArbitrumPrecompiles {
    eth: EthPrecompiles,
    env: ArbitrumPrecompileEnv,
    /// Standard + active Arbitrum precompile addresses. Both depend only on
    /// `(execution_mode, env.current_arbos_version)`, cached statically per band.
    warm_addresses: &'static AddressSet,
}

impl ArbitrumPrecompiles {
    pub fn is_classic(&self) -> bool {
        self.env.execution_mode == crate::arbitrum::ArbitrumExecutionMode::Classic
    }

    pub fn set_current_l1_block_number(&mut self, l1_block_number: u64) {
        self.env.current_l1_block_number = l1_block_number;
    }

    pub fn new(spec: ArbitrumHardfork) -> Self {
        Self::new_with_env(spec, ArbitrumPrecompileEnv::default())
    }

    pub fn new_with_env(spec: ArbitrumHardfork, mut env: ArbitrumPrecompileEnv) -> Self {
        let is_classic = env.execution_mode == crate::arbitrum::ArbitrumExecutionMode::Classic;
        if is_classic {
            env.current_arbos_version = 0;
        }
        let mut eth = EthPrecompiles::new(spec.into());
        eth.precompiles = Self::eth_precompiles(env.current_arbos_version);
        let warm_addresses =
            Self::cached_warm_addresses(is_classic, eth.precompiles, env.current_arbos_version);
        Self {
            eth,
            env,
            warm_addresses,
        }
    }

    fn cached_warm_addresses(
        is_classic: bool,
        eth: &Precompiles,
        arbos_version: u64,
    ) -> &'static AddressSet {
        static BANDS: [std::sync::OnceLock<AddressSet>; 6] = [
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
            std::sync::OnceLock::new(),
        ];
        if is_classic {
            return BANDS[0].get_or_init(|| {
                let mut addresses = eth.addresses_set().clone();
                addresses.extend(classic::addresses());
                addresses
            });
        }
        let band = if arbos_version >= ARBOS_VERSION_TRANSACTION_FILTERING {
            5
        } else if arbos_version >= ARBOS_VERSION_BLS_PRECOMPILES {
            4
        } else if arbos_version >= ARBOS_VERSION_NATIVE_TOKEN {
            3
        } else if arbos_version >= ARBOS_VERSION_STYLUS {
            2
        } else {
            1
        };
        BANDS[band].get_or_init(|| Self::build_warm_addresses(eth, arbos_version))
    }

    fn build_warm_addresses(eth: &Precompiles, arbos_version: u64) -> AddressSet {
        let mut addresses = eth.addresses_set().clone();
        addresses.extend(
            ArbitrumPrecompile::ALL
                .into_iter()
                .filter(|precompile| precompile.is_active(arbos_version))
                .map(ArbitrumPrecompile::address),
        );
        addresses
    }

    fn eth_precompiles(arbos_version: u64) -> &'static Precompiles {
        if arbos_version >= ARBOS_VERSION_BLS_PRECOMPILES {
            Precompiles::osaka()
        } else if arbos_version >= ARBOS_VERSION_STYLUS {
            cancun_with_p256()
        } else {
            Precompiles::berlin()
        }
    }
}

impl<DB: Database + DatabaseRef> PrecompileProvider<ArbitrumContext<DB>> for ArbitrumPrecompiles {
    type Output = InterpreterResult;

    fn set_spec(&mut self, spec: ArbitrumHardfork) -> bool {
        let spec_id = spec.into();
        let precompiles = Self::eth_precompiles(self.env.current_arbos_version);
        let changed = self.eth.spec != spec_id || !std::ptr::eq(self.eth.precompiles, precompiles);
        self.eth.spec = spec_id;
        self.eth.precompiles = precompiles;
        changed
    }

    fn run(
        &mut self,
        context: &mut ArbitrumContext<DB>,
        inputs: &CallInputs,
    ) -> Result<Option<InterpreterResult>, String> {
        if self.is_classic() {
            return classic::run(
                &mut self.eth,
                context,
                inputs,
                self.env.classic_modexp_upgrades,
                self.env.classic_builtin_upgrades,
            );
        }
        let address = inputs.bytecode_address;
        let Some(precompile) = ArbitrumPrecompile::from_address(address)
            .filter(|precompile| precompile.is_active(self.env.current_arbos_version))
        else {
            return PrecompileProvider::<ArbitrumContext<DB>>::run(&mut self.eth, context, inputs);
        };

        if matches!(precompile, ArbitrumPrecompile::ArbDebug) && !self.env.allow_debug_precompiles {
            let result = empty_revert(inputs.gas_limit, inputs.gas_limit);
            return Ok(Some(to_interpreter_result(
                inputs.gas_limit,
                inputs.reservoir,
                result,
            )?));
        }

        let data = match &inputs.input {
            CallInput::SharedBuffer(range) => {
                let (_, _, _, _, _, local) = revm::context::ContextTr::all_mut(context);
                local
                    .shared_memory_buffer_slice(range.clone())
                    .map(|slice| Bytes::copy_from_slice(&slice))
                    .unwrap_or_default()
            }
            CallInput::Bytes(bytes) => bytes.clone(),
        };

        let result = execute_arbitrum_precompile(
            &self.env,
            precompile,
            context,
            ArbitrumPrecompileCall {
                bytecode_address: address,
                target_address: inputs.target_address,
                caller: inputs.caller,
                value: inputs.call_value(),
                data: data.as_ref(),
                gas_limit: inputs.gas_limit,
                is_static: inputs.is_static,
                is_delegated_or_callcode: matches!(
                    inputs.scheme,
                    CallScheme::CallCode | CallScheme::DelegateCall
                ),
            },
        );

        Ok(Some(to_interpreter_result(
            inputs.gas_limit,
            inputs.reservoir,
            result,
        )?))
    }

    fn warm_addresses(&self) -> &AddressSet {
        self.warm_addresses
    }

    fn contains(&self, address: &RevmAddress) -> bool {
        if self.is_classic() {
            return classic::addresses().any(|a| a == *address)
                || PrecompileProvider::<ArbitrumContext<DB>>::contains(&self.eth, address);
        }
        ArbitrumPrecompile::from_address(*address)
            .is_some_and(|precompile| precompile.is_active(self.env.current_arbos_version))
            || PrecompileProvider::<ArbitrumContext<DB>>::contains(&self.eth, address)
    }
}

fn cancun_with_p256() -> &'static Precompiles {
    static INSTANCE: OnceBox<Precompiles> = OnceBox::new();
    INSTANCE.get_or_init(|| {
        let mut precompiles = Precompiles::cancun().clone();
        precompiles.extend([secp256r1::P256VERIFY]);
        Box::new(precompiles)
    })
}

#[cfg(test)]
mod tests {
    use super::util::{alias_l1_address, copy_gas, inverse_alias_l1_address, signed_diff};
    use super::*;
    use crate::arbitrum::arbos_state;
    use crate::arbitrum::evm::ArbPosterCharge;
    use alloy::sol_types::SolCall;
    use revm::bytecode::Bytecode;
    use revm::context::JournalTr;
    use revm::database::in_memory_db::CacheDB;
    use revm::database::EmptyDB;
    use revm::handler::PrecompileProvider;
    use revm::interpreter::{CallValue, InstructionResult};
    use revm::precompile::u64_to_address;
    use revm::primitives::KECCAK_EMPTY;
    use revm::{Context, MainContext};

    fn context() -> ArbitrumContext<CacheDB<EmptyDB>> {
        let db = CacheDB::new(EmptyDB::default());
        let mut context = Context::mainnet()
            .with_tx(ArbitrumTxEnv::default())
            .with_block(BlockEnv::default())
            .with_cfg(CfgEnv::new_with_spec(ArbitrumHardfork::Prague))
            .with_db(db)
            .with_chain(ArbitrumExecutionContext::default());
        revm::context::ContextTr::journal_mut(&mut context)
            .load_account(arbos_state::ARBOS_STATE_ADDRESS)
            .expect("load ArbOS state account");
        context
    }

    #[test]
    fn registers_phase_one_precompile_addresses() {
        let precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 60,
                ..Default::default()
            },
        );

        for address in ArbitrumPrecompile::ALL.map(ArbitrumPrecompile::address) {
            assert!(
                PrecompileProvider::<ArbitrumContext<EmptyDB>>::contains(&precompiles, &address),
                "missing Arbitrum precompile {address:?}"
            );
        }
    }

    #[test]
    fn active_precompiles_match_nitro_arbos_version_bands() {
        let contains = |arbos_version, address| {
            let precompiles = ArbitrumPrecompiles::new_with_env(
                ArbitrumHardfork::Prague,
                ArbitrumPrecompileEnv {
                    current_arbos_version: arbos_version,
                    ..Default::default()
                },
            );
            PrecompileProvider::<ArbitrumContext<EmptyDB>>::contains(&precompiles, &address)
        };
        let is_warm = |arbos_version, address| {
            let precompiles = ArbitrumPrecompiles::new_with_env(
                ArbitrumHardfork::Prague,
                ArbitrumPrecompileEnv {
                    current_arbos_version: arbos_version,
                    ..Default::default()
                },
            );
            let contains =
                PrecompileProvider::<ArbitrumContext<EmptyDB>>::warm_addresses(&precompiles)
                    .contains(&address);
            contains
        };

        assert!(!contains(29, ARB_WASM_ADDRESS));
        assert!(!is_warm(29, ARB_WASM_ADDRESS));
        assert!(contains(30, ARB_WASM_ADDRESS));
        assert!(is_warm(30, ARB_WASM_ADDRESS));
        assert!(!contains(29, ARB_WASM_CACHE_ADDRESS));
        assert!(!is_warm(29, ARB_WASM_CACHE_ADDRESS));
        assert!(contains(30, ARB_WASM_CACHE_ADDRESS));
        assert!(is_warm(30, ARB_WASM_CACHE_ADDRESS));
        assert!(!contains(40, ARB_NATIVE_TOKEN_MANAGER_ADDRESS));
        assert!(!is_warm(40, ARB_NATIVE_TOKEN_MANAGER_ADDRESS));
        assert!(contains(41, ARB_NATIVE_TOKEN_MANAGER_ADDRESS));
        assert!(is_warm(41, ARB_NATIVE_TOKEN_MANAGER_ADDRESS));
        assert!(!contains(59, ARB_FILTERED_TRANSACTIONS_MANAGER_ADDRESS));
        assert!(!is_warm(59, ARB_FILTERED_TRANSACTIONS_MANAGER_ADDRESS));
        assert!(contains(60, ARB_FILTERED_TRANSACTIONS_MANAGER_ADDRESS));
        assert!(is_warm(60, ARB_FILTERED_TRANSACTIONS_MANAGER_ADDRESS));
    }

    #[test]
    fn standard_precompiles_match_nitro_arbos_version_bands() {
        let contains = |arbos_version, address| {
            let precompiles = ArbitrumPrecompiles::new_with_env(
                ArbitrumHardfork::Prague,
                ArbitrumPrecompileEnv {
                    current_arbos_version: arbos_version,
                    ..Default::default()
                },
            );
            PrecompileProvider::<ArbitrumContext<EmptyDB>>::contains(&precompiles, &address)
        };
        let is_warm = |arbos_version, address| {
            let precompiles = ArbitrumPrecompiles::new_with_env(
                ArbitrumHardfork::Prague,
                ArbitrumPrecompileEnv {
                    current_arbos_version: arbos_version,
                    ..Default::default()
                },
            );
            let contains =
                PrecompileProvider::<ArbitrumContext<EmptyDB>>::warm_addresses(&precompiles)
                    .contains(&address);
            contains
        };

        let ecrecover = u64_to_address(0x01);
        let blake2f = u64_to_address(0x09);
        let kzg = u64_to_address(0x0a);
        let bls_g1_add = u64_to_address(0x0b);
        let bls_map_g2 = u64_to_address(0x11);
        let p256 = u64_to_address(0x100);

        assert!(contains(11, ecrecover));
        assert!(contains(11, blake2f));
        assert!(!contains(11, kzg));
        assert!(!is_warm(11, kzg));
        assert!(!contains(11, p256));
        assert!(!is_warm(11, p256));
        assert!(!contains(11, bls_g1_add));

        assert!(contains(30, kzg));
        assert!(is_warm(30, kzg));
        assert!(contains(30, p256));
        assert!(is_warm(30, p256));
        assert!(!contains(30, bls_g1_add));
        assert!(!is_warm(30, bls_g1_add));

        assert!(contains(49, p256));
        assert!(!contains(49, bls_map_g2));

        assert!(contains(50, kzg));
        assert!(contains(50, p256));
        assert!(contains(50, bls_g1_add));
        assert!(contains(50, bls_map_g2));
    }

    #[test]
    fn disabled_standard_precompile_is_not_executed() {
        let mut context = context();
        let mut precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 11,
                ..Default::default()
            },
        );
        let kzg = u64_to_address(0x0a);
        let inputs = CallInputs {
            input: CallInput::Bytes(Bytes::new()),
            return_memory_offset: 0..0,
            gas_limit: 100_000,
            bytecode_address: kzg,
            reservoir: 0,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: kzg,
            caller: Address::from([1; 20]),
            value: CallValue::default(),
            scheme: CallScheme::Call,
            is_static: false,
            charged_new_account_state_gas: false,
        };

        let result = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut context,
            &inputs,
        )
        .expect("provider run should not fail");

        assert!(result.is_none());
    }

    #[test]
    fn current_poster_charge_units_are_not_added_twice() {
        let mut context = context();
        let l1_key = arbos_state::child_key(&[], arbos_state::L1_PRICING_SUBSPACE);
        let units_slot = arbos_state::slot_at(&l1_key, arbos_state::L1_UNITS_SINCE_UPDATE_OFFSET);
        revm::context::ContextTr::journal_mut(&mut context)
            .sstore(
                arbos_state::ARBOS_STATE_ADDRESS,
                units_slot,
                U256::from(1_023),
            )
            .expect("write units since update");
        context
            .chain_mut()
            .set_current_poster_charge(ArbPosterCharge {
                calldata_units: 23,
                poster_fee: U256::from(5),
                ..Default::default()
            });

        let mut precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 20,
                current_tx_l1_gas_units: 23,
                ..Default::default()
            },
        );
        let data = abi::IArbGasInfo::getL1PricingUnitsSinceUpdateCall {}.abi_encode();
        let inputs = CallInputs {
            input: CallInput::Bytes(Bytes::from(data)),
            return_memory_offset: 0..0,
            gas_limit: 100_000,
            bytecode_address: ARB_GAS_INFO_ADDRESS,
            reservoir: 0,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: ARB_GAS_INFO_ADDRESS,
            caller: Address::from([1; 20]),
            value: CallValue::default(),
            scheme: CallScheme::Call,
            is_static: false,
            charged_new_account_state_gas: false,
        };

        let result = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut context,
            &inputs,
        )
        .expect("provider run should not fail")
        .expect("ArbGasInfo should be handled");

        assert_eq!(result.result, InstructionResult::Return);
        assert_eq!(
            abi::IArbGasInfo::getL1PricingUnitsSinceUpdateCall::abi_decode_returns(
                result.output.as_ref()
            )
            .expect("decode return"),
            1_023
        );
    }

    #[test]
    fn provider_charges_context_gas_for_view_precompiles() {
        let mut context = context();
        let mut precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 11,
                ..Default::default()
            },
        );
        let data = abi::IArbSys::arbBlockNumberCall {}.abi_encode();
        let inputs = CallInputs {
            input: CallInput::Bytes(Bytes::from(data)),
            return_memory_offset: 0..0,
            gas_limit: 100_000,
            bytecode_address: ARB_SYS_ADDRESS,
            reservoir: 0,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: ARB_SYS_ADDRESS,
            caller: Address::from([1; 20]),
            value: CallValue::default(),
            scheme: CallScheme::Call,
            is_static: false,
            charged_new_account_state_gas: false,
        };

        let result = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut context,
            &inputs,
        )
        .expect("provider run should not fail")
        .expect("ArbSys should be handled");

        assert_eq!(result.result, InstructionResult::Return);
        assert_eq!(
            result.gas.total_gas_spent(),
            STORAGE_READ_GAS + copy_gas(32)
        );
    }

    #[test]
    fn precompile_multigas_distinguishes_argument_and_result_copy_oog() {
        let caller = Address::from([1; 20]);
        let gas_limit = STORAGE_READ_GAS + copy_gas(32) - 1;
        let inputs = |address, data| CallInputs {
            input: CallInput::Bytes(Bytes::from(data)),
            return_memory_offset: 0..0,
            gas_limit,
            bytecode_address: address,
            reservoir: 0,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: address,
            caller,
            value: CallValue::default(),
            scheme: CallScheme::StaticCall,
            is_static: true,
            charged_new_account_state_gas: false,
        };
        let mut precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 60,
                ..Default::default()
            },
        );

        let mut args_oog_context = context();
        args_oog_context
            .chain_mut()
            .begin_multi_gas(60, Default::default());
        let args_oog = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut args_oog_context,
            &inputs(
                ARB_INFO_ADDRESS,
                abi::IArbInfo::getBalanceCall {
                    account: Address::ZERO,
                }
                .abi_encode(),
            ),
        )
        .expect("provider run should not fail")
        .expect("ArbInfo should be handled");
        assert_eq!(args_oog.result, InstructionResult::Revert);
        assert_eq!(
            args_oog_context
                .chain()
                .multi_gas()
                .get(ArbResourceKind::StorageAccessRead),
            0
        );
        assert_eq!(
            args_oog_context
                .chain()
                .multi_gas()
                .get(ArbResourceKind::L2Calldata),
            0
        );

        let mut result_oog_context = context();
        result_oog_context
            .chain_mut()
            .begin_multi_gas(60, Default::default());
        let result_oog = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut result_oog_context,
            &inputs(
                ARB_SYS_ADDRESS,
                abi::IArbSys::arbBlockNumberCall {}.abi_encode(),
            ),
        )
        .expect("provider run should not fail")
        .expect("ArbSys should be handled");
        assert_eq!(result_oog.result, InstructionResult::PrecompileOOG);
        assert_eq!(
            result_oog_context
                .chain()
                .multi_gas()
                .get(ArbResourceKind::StorageAccessRead),
            STORAGE_READ_GAS
        );
    }

    #[test]
    fn arb_owner_multigas_is_free_only_for_authorized_calls() {
        let caller = Address::from([7; 20]);
        let data = abi::IArbOwner::isChainOwnerCall { addr: caller }.abi_encode();
        let inputs = CallInputs {
            input: CallInput::Bytes(Bytes::from(data)),
            return_memory_offset: 0..0,
            gas_limit: 100_000,
            bytecode_address: ARB_OWNER_ADDRESS,
            reservoir: 0,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: ARB_OWNER_ADDRESS,
            caller,
            value: CallValue::default(),
            scheme: CallScheme::StaticCall,
            is_static: true,
            charged_new_account_state_gas: false,
        };
        let mut precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 60,
                ..Default::default()
            },
        );

        let mut unauthorized_context = context();
        unauthorized_context
            .chain_mut()
            .begin_multi_gas(60, Default::default());
        let unauthorized = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut unauthorized_context,
            &inputs,
        )
        .expect("provider run should not fail")
        .expect("ArbOwner should be handled");
        assert_eq!(unauthorized.result, InstructionResult::Revert);
        assert!(
            unauthorized_context
                .chain()
                .multi_gas()
                .get(ArbResourceKind::StorageAccessRead)
                > 0
        );

        let mut authorized_context = context();
        {
            let mut storage =
                state::ArbStorage::new_with_initial_gas(&mut authorized_context, u64::MAX, 0);
            let owners_key = storage.chain_owner_key();
            storage
                .address_set_add(&owners_key, caller)
                .expect("add chain owner");
        }
        authorized_context
            .chain_mut()
            .begin_multi_gas(60, Default::default());
        let authorized = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut authorized_context,
            &inputs,
        )
        .expect("provider run should not fail")
        .expect("ArbOwner should be handled");
        assert_eq!(authorized.result, InstructionResult::Return);
        assert_eq!(authorized_context.chain().multi_gas().total(), 0);
    }

    #[test]
    fn p256_gas_matches_nitro_arbos_transition() {
        let p256_gas = |arbos_version| {
            let mut context = context();
            let mut precompiles = ArbitrumPrecompiles::new_with_env(
                ArbitrumHardfork::Prague,
                ArbitrumPrecompileEnv {
                    current_arbos_version: arbos_version,
                    ..Default::default()
                },
            );
            let p256 = u64_to_address(0x100);
            let inputs = CallInputs {
                input: CallInput::Bytes(Bytes::new()),
                return_memory_offset: 0..0,
                gas_limit: 100_000,
                bytecode_address: p256,
                reservoir: 0,
                known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
                target_address: p256,
                caller: Address::from([1; 20]),
                value: CallValue::default(),
                scheme: CallScheme::Call,
                is_static: false,
                charged_new_account_state_gas: false,
            };

            let result = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
                &mut precompiles,
                &mut context,
                &inputs,
            )
            .expect("provider run should not fail")
            .expect("P256 should be active");

            assert_eq!(result.result, InstructionResult::Return);
            result.gas.total_gas_spent()
        };

        assert_eq!(p256_gas(30), 3_450);
        assert_eq!(p256_gas(49), 3_450);
        assert_eq!(p256_gas(50), 6_900);
    }

    #[test]
    fn provider_checks_arb_owner_access_before_selector_decode() {
        let mut context = context();
        let mut precompiles = ArbitrumPrecompiles::new_with_env(
            ArbitrumHardfork::Prague,
            ArbitrumPrecompileEnv {
                current_arbos_version: 60,
                ..Default::default()
            },
        );
        let inputs = CallInputs {
            input: CallInput::Bytes(Bytes::copy_from_slice(&[0xff, 0xff, 0xff, 0xff])),
            return_memory_offset: 0..0,
            gas_limit: 10_000_000,
            bytecode_address: ARB_OWNER_ADDRESS,
            reservoir: 0,
            known_bytecode: (KECCAK_EMPTY, Bytecode::default()),
            target_address: ARB_OWNER_ADDRESS,
            caller: Address::from([1; 20]),
            value: CallValue::default(),
            scheme: CallScheme::Call,
            is_static: false,
            charged_new_account_state_gas: false,
        };

        let result = PrecompileProvider::<ArbitrumContext<CacheDB<EmptyDB>>>::run(
            &mut precompiles,
            &mut context,
            &inputs,
        )
        .expect("provider run should not fail")
        .expect("ArbOwner should be handled");

        assert_eq!(result.result, InstructionResult::Revert);
        assert!(result.gas.remaining() < inputs.gas_limit);
        assert!(result.gas.total_gas_spent() < inputs.gas_limit);
    }

    #[test]
    fn l1_aliasing_matches_nitro_offset() {
        assert_eq!(
            alias_l1_address(Address::ZERO),
            address!("1111000000000000000000000000000000001111")
        );
        assert_eq!(
            alias_l1_address(address!("ffffffffffffffffffffffffffffffffffffffff")),
            address!("1111000000000000000000000000000000001110")
        );
        let address = address!("2222000000000000000000000000000000002222");
        assert_eq!(inverse_alias_l1_address(alias_l1_address(address)), address);
    }

    #[test]
    fn signed_diff_encodes_negative_twos_complement() {
        assert_eq!(
            signed_diff(U256::from(9), U256::from(4)).into_raw(),
            U256::from(5)
        );
        assert_eq!(
            signed_diff(U256::from(4), U256::from(9)).into_raw(),
            U256::ZERO.wrapping_sub(U256::from(5))
        );
    }
}
