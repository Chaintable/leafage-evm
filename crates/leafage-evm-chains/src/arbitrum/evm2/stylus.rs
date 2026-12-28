//! Stylus/WASM execution engine bridge for `evm2`.
//!
//! Invoked via [`super::instructions::stylus_entry`] (`0xef` at `pc == 0`) on
//! deployable Stylus contracts. Reuses `ArbWasm`, `StylusRuntime`, and all Nitro
//! memory/ink/MultiGas pricing rules 1:1 with `evm/stylus.rs`.

use super::{multigas::sstore_multi_gas, ArbitrumEvmTypes};
use crate::arbitrum::arbos_state::evm2_arbos;
use crate::arbitrum::evm::{ArbMultiGas, ArbResourceKind};
use crate::arbitrum::precompile::{
    ape_on_create, failed_hostio_response, ArbWasm, HostioHandler, NativeAsmCacheKey,
    PreparedStylusProgram, StylusCompiler, StylusExecInput, StylusOutcome, StylusRuntime,
};
use alloy::primitives::{Address, Bytes, Log, B256, KECCAK256_EMPTY, U256};
use evm2::{
    bytecode::Bytecode,
    interpreter::{
        derive_create_destination, op, Gas, Host, InstrStop, Interpreter, InterpreterState,
        Message, MessageExt, MessageKind, Result as InstrResult,
    },
    version::{GasId, GasParams},
    Evm, EvmFeatures, ExecutionError, HostError,
};
use std::sync::LazyLock;

const API_STATUS_SUCCESS: u8 = 0;
const API_STATUS_FAILURE: u8 = 1;
const API_STATUS_OUT_OF_GAS: u8 = 2;
const API_STATUS_WRITE_PROTECTION: u8 = 3;

const ARBOS_SET_TRIE_SLOTS_OUT_OF_GAS: u64 = 50;

const CALL_STATUS_SUCCESS: u8 = 0;
const CALL_STATUS_FAILURE: u8 = 2;

const EXTCODE_SIZE_GAS_EIP150: u64 = 700;
const DEFAULT_MAX_CODE_SIZE: u64 = 24_576;

const WRITE_PROTECTION_ERROR: &[u8] = b"write protection";
const OUT_OF_GAS_ERROR: &[u8] = b"out of gas";
const MALFORMED_REQUEST_ERROR: &[u8] = b"malformed request";

const ARBOS_STYLUS_FIXES: u64 = 31;
const ARBOS_PAGE_LIMIT: u64 = 59;
const ARBOS_RECENT_WASMS: u64 = 60;
const ARBOS_MULTI_GAS_REFUND_FIX: u64 = 61;

static SSTORE_STOP_BYTECODE: LazyLock<Bytecode> =
    LazyLock::new(|| Bytecode::new_legacy(Bytes::from_static(&[op::SSTORE, op::STOP])));

#[rustfmt::skip]
const MEMORY_EXPONENTS: [u32; 129] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 3, 3, 4, 5, 5, 6, 7, 8, 9, 11, 12, 14, 17, 19, 22, 25, 29, 33, 38,
    43, 50, 57, 65, 75, 85, 98, 112, 128, 147, 168, 193, 221, 253, 289, 331, 379, 434, 497, 569,
    651, 745, 853, 976, 1117, 1279, 1463, 1675, 1917, 2194, 2511, 2874, 3290, 3765, 4309, 4932,
    5645, 6461, 7395, 8464, 9687, 11087, 12689, 14523, 16621, 19024, 21773, 24919, 28521, 32642,
    37359, 42758, 48938, 56010, 64104, 73368, 83971, 96106, 109994, 125890, 144082, 164904, 188735,
    216010, 247226, 282953, 323844, 370643, 424206, 485509, 555672, 635973, 727880, 833067, 953456,
    1091243, 1248941, 1429429, 1636000, 1872423, 2143012, 2452704, 2807151, 3212820, 3677113,
    4208502, 4816684, 5512756, 6309419, 7221210, 8264766, 9459129, 10826093, 12390601, 14181199,
    16230562, 18576084, 21260563, 24332984, 27849408, 31873999,
];

#[inline]
pub(crate) fn init_gas(program: &PreparedStylusProgram) -> u64 {
    let base = (program.min_init_gas as u64).saturating_mul(128);
    let dyno = (program.init_cost as u64).saturating_mul((program.init_cost_scalar as u64) * 2);
    base.saturating_add(dyno.div_ceil(100))
}

#[inline]
pub(crate) fn cached_gas(program: &PreparedStylusProgram) -> u64 {
    let base = (program.min_cached_init_gas as u64).saturating_mul(32);
    let dyno = (program.cached_cost as u64).saturating_mul((program.cached_cost_scalar as u64) * 2);
    base.saturating_add(dyno.div_ceil(100))
}

#[inline]
pub(crate) fn evm_memory_cost(size: u64) -> u64 {
    let words = size.div_ceil(32);
    words
        .saturating_mul(3)
        .saturating_add(words.saturating_mul(words) / 512)
}

#[inline]
pub(crate) fn memory_exp(pages: u16) -> u64 {
    match MEMORY_EXPONENTS.get(pages as usize) {
        Some(value) => *value as u64,
        None => u64::MAX,
    }
}

#[inline]
pub(crate) fn memory_gas_cost(
    new: u16,
    open: u16,
    ever: u16,
    free_pages: u16,
    page_gas: u16,
) -> u64 {
    let new_open = open.saturating_add(new);
    let new_ever = ever.max(new_open);
    if new_ever <= free_pages {
        return 0;
    }
    let sub_free = |pages: u16| pages.saturating_sub(free_pages);
    let adding = sub_free(new_open).saturating_sub(sub_free(open));
    let linear = (adding as u64).saturating_mul(page_gas as u64);
    let expand = memory_exp(new_ever).saturating_sub(memory_exp(ever));
    linear.saturating_add(expand)
}

#[derive(Debug, Eq, PartialEq)]
enum StylusFrameDisposition {
    Complete {
        stop: InstrStop,
        output: Bytes,
        spend_all: bool,
    },
    Infrastructure(&'static str),
}

fn stylus_frame_disposition(outcome: StylusOutcome, output: Vec<u8>) -> StylusFrameDisposition {
    match outcome {
        StylusOutcome::Success => StylusFrameDisposition::Complete {
            stop: InstrStop::Return,
            output: Bytes::from(output),
            spend_all: false,
        },
        StylusOutcome::Revert => StylusFrameDisposition::Complete {
            stop: InstrStop::Revert,
            output: Bytes::from(output),
            spend_all: false,
        },
        StylusOutcome::Failure => StylusFrameDisposition::Complete {
            stop: InstrStop::Revert,
            output: Bytes::new(),
            spend_all: false,
        },
        StylusOutcome::OutOfInk => StylusFrameDisposition::Complete {
            stop: InstrStop::OutOfGas,
            output: Bytes::new(),
            spend_all: true,
        },
        StylusOutcome::OutOfStack => StylusFrameDisposition::Complete {
            stop: InstrStop::CallTooDeep,
            output: Bytes::new(),
            spend_all: true,
        },
        StylusOutcome::NativeStackOverflow => StylusFrameDisposition::Infrastructure(
            "Stylus native stack overflow during off-chain execution",
        ),
    }
}

fn finish_with_output(
    state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
    stop: InstrStop,
    output: &[u8],
) -> InstrResult {
    if !output.is_empty() {
        state.memory().resize(0, output.len())?;
        state.memory().set(0, output);
        state.set_output(0..output.len() as u32);
    } else {
        state.set_output(0..0);
    }
    Err(stop)
}

/// Executes a Stylus contract frame from the `0xef` instruction hook.
pub(crate) fn execute_stylus_instruction(
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArbitrumEvmTypes>,
) -> InstrResult {
    let code = state.message().code.original_bytes();
    let code_hash = state.message().code.hash_slow();
    let calldata = Bytes::copy_from_slice(state.input());
    let contract = state.message().destination;
    let caller = state.message().caller;
    let value = state.message().value;
    let is_static = state.is_static();
    let frame_depth = state.message().depth;
    let gas_limit = gas.remaining();

    let arbos_version =
        ArbWasm::arbos_version_for_execution(state.host()).map_err(|err| state.fail(err))?;
    let starting_multi_gas = state.host().ext().exec.multi_gas_total();
    let timestamp = state.host().block().timestamp.saturating_to::<u64>();

    let prepared =
        match ArbWasm::prepare_stylus_program(state.host(), code_hash, timestamp, arbos_version)
            .map_err(|err| state.fail(err))?
        {
            Some(prepared) => prepared,
            None => {
                gas.spend_all();
                state.set_output(0..0);
                return Err(InstrStop::NotActivated);
            }
        };
    if prepared.module_hash == B256::ZERO {
        return Err(state.fail(ExecutionError::Fatal(
            "active Stylus program has no module hash".into(),
        )));
    }

    let recent_hit = prepared.arbos_version >= ARBOS_RECENT_WASMS
        && state
            .host()
            .ext_mut()
            .exec
            .insert_recent_wasm(code_hash, prepared.block_cache_size);
    let cached_for_gas = prepared.cached || recent_hit;

    let open = state.host().ext().exec.stylus_pages_open();
    let ever = state.host().ext().exec.stylus_pages_ever();
    let mut precharge = memory_gas_cost(
        prepared.footprint,
        open,
        ever,
        prepared.free_pages,
        prepared.page_gas,
    );
    if cached_for_gas || prepared.version > 1 {
        precharge = precharge.saturating_add(cached_gas(&prepared));
    }
    if !cached_for_gas {
        precharge = precharge.saturating_add(init_gas(&prepared));
    }

    let new_open = open.saturating_add(prepared.footprint);
    let over_page_limit = prepared.arbos_version >= ARBOS_PAGE_LIMIT
        && prepared.page_limit > 0
        && new_open > prepared.page_limit;
    if over_page_limit || gas.spend(precharge).is_err() {
        gas.spend_all();
        if arbos_version >= ARBOS_MULTI_GAS_REFUND_FIX {
            state.host().ext_mut().exec.attribute_wasm_computation(
                starting_multi_gas,
                gas_limit,
                gas.remaining(),
            );
        } else {
            state
                .host()
                .ext_mut()
                .exec
                .leave_multi_gas_unattributed(gas_limit);
        }
        state.set_output(0..0);
        return Err(InstrStop::OutOfGas);
    }

    state
        .host()
        .ext_mut()
        .exec
        .set_stylus_pages_open(open.saturating_add(prepared.footprint));

    let cache_key = NativeAsmCacheKey::native(
        prepared.module_hash,
        prepared.version,
        StylusCompiler::Singlepass,
        false,
    );
    let asm = match StylusRuntime::cached_asm_from_env(&cache_key) {
        Ok(Some(asm)) => asm,
        Ok(None) => {
            let wasm = match ArbWasm::decode_stylus_wasm_for_execution(
                state.host(),
                &code,
                prepared.max_wasm_size,
                prepared.arbos_version,
            ) {
                Ok(Some(wasm)) => wasm,
                Ok(None) => {
                    state.host().ext_mut().exec.set_stylus_pages_open(open);
                    return Err(state.fail(ExecutionError::Fatal(
                        "active Stylus program has invalid execution code".into(),
                    )));
                }
                Err(err) => {
                    state.host().ext_mut().exec.set_stylus_pages_open(open);
                    return Err(state.fail(err));
                }
            };
            match StylusRuntime::compile_cached_from_env(cache_key, &wasm) {
                Ok(asm) => asm,
                Err(err) => {
                    state.host().ext_mut().exec.set_stylus_pages_open(open);
                    return Err(state.fail(ExecutionError::Fatal(err.message().into())));
                }
            }
        }
        Err(err) => {
            state.host().ext_mut().exec.set_stylus_pages_open(open);
            return Err(state.fail(ExecutionError::Fatal(err.message().into())));
        }
    };

    let reentrant = state.host().ext().exec.contract_is_reentrant(contract);
    let l1_block_number =
        match evm2_arbos::try_blockhashes_l1_block_number(state.host().state_mut()) {
            Ok(num) => num,
            Err(err) => {
                state.host().ext_mut().exec.set_stylus_pages_open(open);
                return Err(state.fail(err));
            }
        };

    let (input, gas_params, max_code_size) = {
        let host = state.host();
        let basefee_u128 = host.block().basefee.saturating_to::<u128>();
        let exec_input = StylusExecInput {
            arbos_version: prepared.arbos_version,
            block_basefee: host.block().basefee,
            chainid: host.version().chain_id,
            block_coinbase: host.block().beneficiary,
            block_gas_limit: host.block().gas_limit.saturating_to::<u64>(),
            block_number: l1_block_number,
            block_timestamp: timestamp,
            contract_address: contract,
            module_hash: prepared.module_hash,
            msg_sender: caller,
            msg_value: value,
            tx_gas_price: U256::from(host.tx_env().ext.effective_gas_price_at(basefee_u128)),
            tx_origin: host.tx_env().origin,
            reentrant: reentrant as u32,
            cached: prepared.cached,
            tracing: false,
            version: prepared.version,
            max_depth: prepared.max_stack_depth,
            ink_price: prepared.ink_price,
        };
        (
            exec_input,
            host.version().gas_params.clone(),
            host.version().max_code_size as u64,
        )
    };

    let supplied = gas.remaining();
    let mut call_gas = supplied;
    let (result, refund, fatal_error) = {
        let mut hostio = StylusEvm2Hostio {
            evm: state.host(),
            contract,
            is_static,
            delegate_caller: caller,
            delegate_value: value,
            frame_depth,
            free_pages: prepared.free_pages,
            page_gas: prepared.page_gas,
            page_limit: prepared.page_limit,
            gas_params,
            max_code_size,
            arbos_version: prepared.arbos_version,
            refund: 0,
            fatal_error: None,
        };
        let res = StylusRuntime::call_from_env(
            asm.as_ref(),
            &calldata,
            input,
            &mut hostio,
            &mut call_gas,
        );
        (res, hostio.refund, hostio.fatal_error)
    };

    state.host().ext_mut().exec.set_stylus_pages_open(open);
    if let Some(error) = fatal_error {
        return Err(state.fail(error));
    }

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(err) => return Err(state.fail(ExecutionError::Fatal(err.message().into()))),
    };

    let wasm_used = supplied.saturating_sub(call_gas);
    let _ = gas.spend(wasm_used);
    gas.record_refund(refund);

    let (stop, output) = match stylus_frame_disposition(outcome.outcome, outcome.output) {
        StylusFrameDisposition::Complete {
            stop,
            output,
            spend_all,
        } => {
            if spend_all {
                gas.spend_all();
            }
            (stop, output)
        }
        StylusFrameDisposition::Infrastructure(msg) => {
            return Err(state.fail(ExecutionError::Fatal(msg.into())));
        }
    };

    if !output.is_empty() && prepared.arbos_version >= ARBOS_STYLUS_FIXES {
        let evm_cost = evm_memory_cost(output.len() as u64);
        if gas_limit < evm_cost {
            gas.spend_all();
            state.host().ext_mut().exec.attribute_wasm_computation(
                starting_multi_gas,
                gas_limit,
                gas.remaining(),
            );
            state.set_output(0..0);
            return Err(InstrStop::OutOfGas);
        }
        let excess = gas.remaining().saturating_sub(gas_limit - evm_cost);
        if excess > 0 {
            let _ = gas.spend(excess);
        }
    }

    state.host().ext_mut().exec.attribute_wasm_computation(
        starting_multi_gas,
        gas_limit,
        gas.remaining(),
    );
    finish_with_output(state, stop, &output)
}

#[inline]
fn create_error(message: &[u8]) -> Vec<u8> {
    let mut resp = Vec::with_capacity(1 + message.len());
    resp.push(0);
    resp.extend_from_slice(message);
    resp
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SubcallScheme {
    Call,
    DelegateCall,
    StaticCall,
}

struct StylusEvm2Hostio<'a, 'db> {
    evm: &'a mut Evm<'db, ArbitrumEvmTypes>,
    contract: Address,
    is_static: bool,
    delegate_caller: Address,
    delegate_value: U256,
    frame_depth: u16,
    free_pages: u16,
    page_gas: u16,
    page_limit: u16,
    gas_params: GasParams,
    max_code_size: u64,
    arbos_version: u64,
    refund: i64,
    fatal_error: Option<ExecutionError>,
}

impl HostioHandler for StylusEvm2Hostio<'_, '_> {
    fn handle(&mut self, req_type: u32, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if self.fatal_error.is_some() {
            return failed_hostio_response(req_type);
        }
        match req_type {
            0 => self.get_bytes32(input),
            1 => self.set_trie_slots(input),
            2 => self.get_transient(input),
            3 => self.set_transient(input),
            4 => self.contract_call(input, SubcallScheme::Call),
            5 => self.contract_call(input, SubcallScheme::DelegateCall),
            6 => self.contract_call(input, SubcallScheme::StaticCall),
            7 => self.create(input, false),
            8 => self.create(input, true),
            9 => self.emit_log(input),
            10 => self.account_balance(input),
            11 => self.account_code(input),
            12 => self.account_code_hash(input),
            13 => self.add_pages(input),
            _ => (Vec::new(), Vec::new(), 0),
        }
    }
}

impl<'db> StylusEvm2Hostio<'_, 'db> {
    #[inline]
    fn latch_fatal_error(&mut self, err: impl Into<ExecutionError>) {
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err.into());
        }
    }

    #[inline]
    fn latch_host_error(&mut self, err: HostError) {
        if let HostError::Execution(exec_err) = err {
            self.latch_fatal_error(exec_err);
        }
    }

    #[inline]
    fn storage_load_cost(&self, is_cold: bool) -> u64 {
        self.gas_params.get(GasId::WarmStorageReadCost)
            + if is_cold {
                self.gas_params.get(GasId::ColdStorageAdditionalCost)
            } else {
                0
            }
    }

    #[inline]
    fn account_touch_cost(&self, is_cold: bool) -> u64 {
        self.gas_params.get(GasId::WarmStorageReadCost)
            + if is_cold {
                self.gas_params.cold_account_additional_cost()
            } else {
                0
            }
    }

    #[inline]
    fn account_code_cost(&self, is_cold: bool) -> u64 {
        let ext_code_cost =
            (self.max_code_size / DEFAULT_MAX_CODE_SIZE).saturating_mul(EXTCODE_SIZE_GAS_EIP150);
        ext_code_cost.saturating_add(self.account_touch_cost(is_cold))
    }

    fn record_account_touch(&mut self, is_cold: bool, with_code: bool) -> u64 {
        let cost = if with_code {
            self.account_code_cost(is_cold)
        } else {
            self.account_touch_cost(is_cold)
        };
        let computation = self.gas_params.get(GasId::WarmStorageReadCost);
        let storage_read = cost.saturating_sub(computation);
        let exec = &mut self.evm.ext_mut().exec;
        exec.record_multi_gas(ArbResourceKind::Computation, computation);
        exec.record_multi_gas(ArbResourceKind::StorageAccessRead, storage_read);
        cost
    }

    fn call_base_cost(&mut self, target: Address, value: U256, budget: u64) -> Option<u64> {
        let transfers_value = !value.is_zero();
        let warm_read = self.gas_params.get(GasId::WarmStorageReadCost);
        let mut total = warm_read;
        if total > budget {
            return None;
        }
        let (is_cold, is_empty) = match self.evm.state_mut().account(&target).map(|mut acc| {
            let is_cold = acc.warm();
            let is_empty = acc.get().is_none_or(evm2::AccountInfo::is_empty);
            (is_cold, is_empty)
        }) {
            Ok(pair) => pair,
            Err(err) => {
                self.latch_fatal_error(err);
                return None;
            }
        };
        if is_cold {
            total = total.saturating_add(self.gas_params.cold_account_additional_cost());
            if total > budget {
                return None;
            }
        }
        let new_account_cost = self.gas_params.get(GasId::NewAccountCost);
        if transfers_value && is_empty {
            total = total.saturating_add(new_account_cost);
            if total > budget {
                return None;
            }
        }
        let transfer_cost = self.gas_params.get(GasId::TransferValueCost);
        if transfers_value {
            total = total.saturating_add(transfer_cost);
            if total > budget {
                return None;
            }
        }
        let mut multi_gas = ArbMultiGas::default();
        multi_gas.record(ArbResourceKind::Computation, warm_read);
        if is_cold {
            multi_gas.record(
                ArbResourceKind::StorageAccessRead,
                self.gas_params.cold_account_additional_cost(),
            );
        }
        if transfers_value && is_empty {
            multi_gas.record(ArbResourceKind::StorageGrowth, new_account_cost);
        }
        if transfers_value {
            multi_gas.record(ArbResourceKind::Computation, transfer_cost);
        }
        self.evm.ext_mut().exec.record_multi_gas_cost(multi_gas);
        Some(total)
    }

    fn get_bytes32(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 32 {
            return (vec![0u8; 32], Vec::new(), 0);
        }
        let key = U256::from_be_slice(&input[..32]);
        let contract = self.contract;
        let load = match Host::sload(self.evm, &contract, &key, false) {
            Ok(load) => load,
            Err(err) => {
                let cost = self.storage_load_cost(false);
                self.latch_host_error(err);
                return (vec![0u8; 32], Vec::new(), cost);
            }
        };
        let cost = self.storage_load_cost(load.is_cold);
        let computation = self.gas_params.get(GasId::WarmStorageReadCost);
        self.evm
            .ext_mut()
            .exec
            .record_multi_gas(ArbResourceKind::Computation, computation);
        if load.is_cold {
            let storage_read = self.gas_params.get(GasId::ColdStorageAdditionalCost);
            self.evm
                .ext_mut()
                .exec
                .record_multi_gas(ArbResourceKind::StorageAccessRead, storage_read);
        }
        (load.value.to_be_bytes::<32>().to_vec(), Vec::new(), cost)
    }

    fn set_trie_slots(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if self.is_static {
            return (vec![API_STATUS_WRITE_PROTECTION], Vec::new(), 0);
        }
        if input.len() < 8 {
            return (vec![API_STATUS_FAILURE], Vec::new(), 0);
        }
        let budget = u64::from_be_bytes(input[..8].try_into().unwrap());
        let contract = self.contract;
        let features = self.evm.version().features;
        let sink_ptr = self.evm.ext().stylus_trace_sink.filter(|ptr| {
            // SAFETY: No concurrent borrow of the inspector is active here.
            unsafe { ptr.as_ref() }
                .inspector_config()
                .steps()
                .contains(op::SSTORE)
        });

        let mut remaining = budget;
        let mut multi_gas = ArbMultiGas::default();
        let mut out_of_gas = false;
        let mut offset = 8;
        while input.len() >= offset + 64 {
            let key = U256::from_be_slice(&input[offset..offset + 32]);
            let value = U256::from_be_slice(&input[offset + 32..offset + 64]);

            // When tracing SSTOREs, emit `step` before `Host::sstore` so `TracingInspector`
            // snapshots pre-write `had_value`, then emit `step_end` after the write/rollback.
            let synth_msg = sink_ptr.map(|_| MessageExt {
                kind: MessageKind::Call,
                depth: self.frame_depth,
                gas_limit: remaining,
                reservoir: 0,
                destination: contract,
                call_target: contract,
                caller: self.delegate_caller,
                code: SSTORE_STOP_BYTECODE.clone(),
                code_address: contract,
                caller_is_static: false,
                ..MessageExt::default()
            });
            let mut synth = synth_msg.as_ref().map(|msg| {
                let mut interp: Interpreter<'_, 'db, ArbitrumEvmTypes> = Interpreter::new(msg);
                interp.prepare_run(self.evm);
                let _ = interp.stack_mut().push(value);
                let _ = interp.stack_mut().push(key);
                interp
            });
            if let (Some(mut ptr), Some(interp)) = (sink_ptr, synth.as_mut()) {
                // SAFETY: Dropped immediately before `self.evm` is accessed below.
                unsafe { ptr.as_mut() }.step(interp);
            }

            let checkpoint = self.evm.state_mut().checkpoint();
            match Host::sstore(self.evm, &contract, &key, &value, false) {
                Ok(vals) => {
                    let slot_cost = self.gas_params.get(GasId::SstoreStatic)
                        + self.gas_params.sstore_dynamic_gas(true, &vals);
                    if slot_cost > remaining {
                        self.evm.state_mut().rollback(checkpoint, features);
                        if let (Some(mut ptr), Some(interp)) = (sink_ptr, synth.as_mut()) {
                            interp.prepare_run(self.evm);
                            // SAFETY: Disjoint single-call borrow of `StylusTraceSink`.
                            unsafe { ptr.as_mut() }.step_end(interp);
                        }
                        remaining = 0;
                        out_of_gas = true;
                        break;
                    }
                    multi_gas.add(sstore_multi_gas(&self.gas_params, &vals));
                    let slot_refund = self.gas_params.sstore_refund(true, &vals);
                    self.refund += slot_refund;
                    remaining -= slot_cost;
                    if let (Some(mut ptr), Some(interp)) = (sink_ptr, synth.as_mut()) {
                        let _ = interp.gas_mut().spend(slot_cost);
                        interp.gas_mut().record_refund(slot_refund);
                        interp.prepare_run(self.evm);
                        // SAFETY: Disjoint single-call borrow of `StylusTraceSink`.
                        unsafe { ptr.as_mut() }.step_end(interp);
                    }
                }
                Err(err) => {
                    self.evm.state_mut().rollback(checkpoint, features);
                    if let (Some(mut ptr), Some(interp)) = (sink_ptr, synth.as_mut()) {
                        interp.prepare_run(self.evm);
                        // SAFETY: Disjoint single-call borrow of `StylusTraceSink`.
                        unsafe { ptr.as_mut() }.step_end(interp);
                    }
                    self.latch_host_error(err);
                    return (
                        vec![API_STATUS_FAILURE],
                        Vec::new(),
                        budget.saturating_sub(remaining),
                    );
                }
            }
            offset += 64;
        }

        let status = if out_of_gas || remaining == 0 {
            if self.arbos_version < ARBOS_SET_TRIE_SLOTS_OUT_OF_GAS {
                API_STATUS_FAILURE
            } else {
                API_STATUS_OUT_OF_GAS
            }
        } else {
            API_STATUS_SUCCESS
        };
        if status == API_STATUS_SUCCESS {
            self.evm.ext_mut().exec.record_multi_gas_cost(multi_gas);
        }
        (vec![status], Vec::new(), budget.saturating_sub(remaining))
    }

    fn get_transient(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 32 {
            return (vec![0u8; 32], Vec::new(), 0);
        }
        let key = U256::from_be_slice(&input[..32]);
        let val = Host::tload(self.evm, &self.contract, &key);
        (val.to_be_bytes::<32>().to_vec(), Vec::new(), 0)
    }

    fn set_transient(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if self.is_static {
            return (vec![API_STATUS_WRITE_PROTECTION], Vec::new(), 0);
        }
        if input.len() < 64 {
            return (vec![API_STATUS_FAILURE], Vec::new(), 0);
        }
        let key = U256::from_be_slice(&input[..32]);
        let val = U256::from_be_slice(&input[32..64]);
        Host::tstore(self.evm, &self.contract, &key, &val);
        (vec![API_STATUS_SUCCESS], Vec::new(), 0)
    }

    fn contract_call(&mut self, input: &[u8], scheme: SubcallScheme) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 68 {
            return (vec![CALL_STATUS_FAILURE], Vec::new(), 0);
        }
        let addr = Address::from_slice(&input[..20]);
        let value = U256::from_be_slice(&input[20..52]);
        let gas_left = u64::from_be_bytes(input[52..60].try_into().unwrap());
        let gas_req = u64::from_be_bytes(input[60..68].try_into().unwrap());
        let calldata = Bytes::copy_from_slice(&input[68..]);

        let is_static = self.is_static || scheme == SubcallScheme::StaticCall;
        if self.is_static && !value.is_zero() {
            return (vec![CALL_STATUS_FAILURE], Vec::new(), 0);
        }
        let Some(base_cost) = self.call_base_cost(addr, value, gas_left) else {
            return (vec![CALL_STATUS_FAILURE], Vec::new(), gas_left);
        };
        let start_gas = gas_left.saturating_sub(base_cost).saturating_mul(63) / 64;
        let mut call_gas = gas_req.min(start_gas);
        if !value.is_zero() {
            call_gas = call_gas.saturating_add(self.gas_params.get(GasId::CallStipend));
        }

        let (kind, destination, call_target, caller, msg_value) = match scheme {
            SubcallScheme::Call => (MessageKind::Call, addr, addr, self.contract, value),
            SubcallScheme::StaticCall => (
                MessageKind::StaticCall,
                addr,
                addr,
                self.contract,
                U256::ZERO,
            ),
            SubcallScheme::DelegateCall => (
                MessageKind::DelegateCall,
                self.contract,
                addr,
                self.delegate_caller,
                self.delegate_value,
            ),
        };

        let (mut code, mut code_address) = match self
            .evm
            .state_mut()
            .account(&call_target)
            .and_then(|mut acc| acc.load_code())
        {
            Ok(code) => (code, call_target),
            Err(err) => {
                self.latch_fatal_error(err);
                return (
                    vec![CALL_STATUS_FAILURE],
                    Vec::new(),
                    base_cost.saturating_add(call_gas),
                );
            }
        };

        if self.evm.feature(EvmFeatures::EIP7702) {
            if let Some(delegated) = code.eip7702_address() {
                match self
                    .evm
                    .state_mut()
                    .account(&delegated)
                    .and_then(|mut acc| {
                        acc.warm();
                        acc.load_code()
                    }) {
                    Ok(delegated_code) => {
                        code = delegated_code;
                        code_address = delegated;
                    }
                    Err(err) => {
                        self.latch_fatal_error(err);
                        return (
                            vec![CALL_STATUS_FAILURE],
                            Vec::new(),
                            base_cost.saturating_add(call_gas),
                        );
                    }
                }
            }
        }

        let mut child_msg: Message<ArbitrumEvmTypes> = MessageExt {
            kind,
            depth: self.frame_depth.saturating_add(1),
            gas_limit: call_gas,
            reservoir: 0,
            destination,
            call_target,
            caller,
            input: calldata.into(),
            value: msg_value,
            code,
            code_address,
            caller_is_static: is_static,
            salt: B256::ZERO,
            ext: (),
            _non_exhaustive: (),
        };

        match Host::execute_message(self.evm, &mut child_msg) {
            Ok(res) => {
                // `Evm::execute_message` settles `res.gas` for `res.stop` (zeroing remaining
                // on halts while preserving remaining on success and frame reverts).
                let returned = res.gas.remaining();
                if res.is_success() {
                    self.refund = self.refund.saturating_add(res.gas.refunded());
                }
                let status = if res.is_success() {
                    CALL_STATUS_SUCCESS
                } else {
                    CALL_STATUS_FAILURE
                };
                let cost = base_cost.saturating_add(call_gas.saturating_sub(returned));
                (vec![status], res.output.to_vec(), cost)
            }
            Err(err) => {
                self.latch_fatal_error(err);
                (
                    vec![CALL_STATUS_FAILURE],
                    Vec::new(),
                    base_cost.saturating_add(call_gas),
                )
            }
        }
    }

    fn create(&mut self, input: &[u8], is_create2: bool) -> (Vec<u8>, Vec<u8>, u64) {
        let header = if is_create2 { 72 } else { 40 };
        let gas = if input.len() >= 8 {
            u64::from_be_bytes(input[0..8].try_into().unwrap())
        } else {
            0
        };
        if self.is_static {
            return (create_error(WRITE_PROTECTION_ERROR), Vec::new(), gas);
        }
        if input.len() < header {
            return (create_error(MALFORMED_REQUEST_ERROR), Vec::new(), gas);
        }
        let endowment = U256::from_be_slice(&input[8..40]);
        let (kind, salt) = if is_create2 {
            (MessageKind::Create2, B256::from_slice(&input[40..72]))
        } else {
            (MessageKind::Create, B256::ZERO)
        };
        let init_code = Bytes::copy_from_slice(&input[header..]);
        let base_cost = if is_create2 {
            self.gas_params.create2_cost(init_code.len())
        } else {
            self.gas_params.get(GasId::Create)
        };
        if gas < base_cost {
            return (create_error(OUT_OF_GAS_ERROR), Vec::new(), gas);
        }
        self.evm
            .ext_mut()
            .exec
            .record_multi_gas(ArbResourceKind::Computation, base_cost);

        let after_base = gas - base_cost;
        let one_64th = after_base / 64;
        let child_gas = after_base - one_64th;

        let creator_nonce = match self
            .evm
            .state_mut()
            .account(&self.contract)
            .map(|acc| acc.nonce())
        {
            Ok(nonce) => nonce,
            Err(err) => {
                self.latch_fatal_error(err);
                return (create_error(b"create frame failed"), Vec::new(), gas);
            }
        };
        let destination = if is_create2 {
            derive_create_destination(
                MessageKind::Create2,
                &self.contract,
                &salt,
                &init_code,
                creator_nonce,
            )
        } else {
            self.contract.create(creator_nonce)
        };
        let is_empty_initcode = init_code.is_empty();
        let mut child_msg: Message<ArbitrumEvmTypes> = MessageExt {
            kind,
            depth: self.frame_depth.saturating_add(1),
            gas_limit: child_gas,
            reservoir: 0,
            destination,
            call_target: destination,
            caller: self.contract,
            input: Bytes::new().into(),
            value: endowment,
            code: Bytecode::new_legacy(init_code),
            code_address: destination,
            caller_is_static: false,
            salt,
            ext: (),
            _non_exhaustive: (),
        };

        match Host::execute_message(self.evm, &mut child_msg) {
            Ok(res) => {
                let returned = res.gas.remaining();
                if res.is_success() {
                    self.refund = self.refund.saturating_add(res.gas.refunded());
                    if self.evm.ext().exec.multi_gas_arbos_version().is_some() {
                        let deposit_cost = (res.output.len() as u64)
                            .saturating_mul(self.gas_params.get(GasId::CodeDepositCost));
                        self.evm
                            .ext_mut()
                            .exec
                            .record_multi_gas(ArbResourceKind::StorageGrowth, deposit_cost);
                    }
                    if is_empty_initcode && self.evm.ext().exec.ape_yield() {
                        if let Some(created) = res.created_address {
                            if let Err(err) = ape_on_create(self.evm, created) {
                                self.latch_fatal_error(err);
                                return (create_error(b"create frame failed"), Vec::new(), gas);
                            }
                        }
                    }
                }
                let cost = gas.saturating_sub(returned.saturating_add(one_64th));
                let address = if res.is_success() {
                    res.created_address.unwrap_or(Address::ZERO)
                } else {
                    Address::ZERO
                };
                let mut resp = Vec::with_capacity(21);
                resp.push(1);
                resp.extend_from_slice(address.as_slice());
                let output = if res.stop == InstrStop::Revert {
                    res.output.to_vec()
                } else {
                    Vec::new()
                };
                (resp, output, cost)
            }
            Err(err) => {
                self.latch_fatal_error(err);
                (create_error(b"create frame failed"), Vec::new(), gas)
            }
        }
    }

    fn emit_log(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if self.is_static {
            return (WRITE_PROTECTION_ERROR.to_vec(), Vec::new(), 0);
        }
        if input.len() < 4 {
            return (MALFORMED_REQUEST_ERROR.to_vec(), Vec::new(), 0);
        }
        let num_topics = u32::from_be_bytes([input[0], input[1], input[2], input[3]]) as usize;
        let topics_end = 4 + num_topics * 32;
        if input.len() < topics_end {
            return (MALFORMED_REQUEST_ERROR.to_vec(), Vec::new(), 0);
        }
        let topics = (0..num_topics)
            .map(|i| B256::from_slice(&input[4 + i * 32..4 + (i + 1) * 32]))
            .collect::<Vec<_>>();
        let data = Bytes::copy_from_slice(&input[topics_end..]);
        const LOG_TOPIC_HISTORY_GAS: u64 = 32 * 8;
        const LOG_DATA_GAS: u64 = 8;
        self.evm.ext_mut().exec.record_multi_gas(
            ArbResourceKind::HistoryGrowth,
            (num_topics as u64)
                .saturating_mul(LOG_TOPIC_HISTORY_GAS)
                .saturating_add((data.len() as u64).saturating_mul(LOG_DATA_GAS)),
        );
        self.evm
            .log(Log::new_unchecked(self.contract, topics, data));
        (Vec::new(), Vec::new(), 0)
    }

    fn account_balance(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 20 {
            return (vec![0u8; 32], Vec::new(), 0);
        }
        let addr = Address::from_slice(&input[..20]);
        let (balance, is_cold) = match self.evm.state_mut().account(&addr).map(|mut acc| {
            let is_cold = acc.warm();
            let bal = if acc.is_destructed() {
                U256::ZERO
            } else {
                acc.balance()
            };
            (bal, is_cold)
        }) {
            Ok(pair) => pair,
            Err(err) => {
                let cost = self.record_account_touch(false, false);
                self.latch_fatal_error(err);
                return (vec![0u8; 32], Vec::new(), cost);
            }
        };
        let cost = self.record_account_touch(is_cold, false);
        (balance.to_be_bytes::<32>().to_vec(), Vec::new(), cost)
    }

    fn account_code_hash(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 20 {
            return (vec![0u8; 32], Vec::new(), 0);
        }
        let addr = Address::from_slice(&input[..20]);
        let (hash, is_cold) = match self.evm.state_mut().account(&addr).map(|mut acc| {
            let is_cold = acc.warm();
            let hash = if acc.is_destructed() || acc.get().is_none_or(evm2::AccountInfo::is_empty) {
                B256::ZERO
            } else {
                let h = acc.code_hash();
                if h.is_zero() {
                    KECCAK256_EMPTY
                } else {
                    h
                }
            };
            (hash, is_cold)
        }) {
            Ok(pair) => pair,
            Err(err) => {
                let cost = self.record_account_touch(false, false);
                self.latch_fatal_error(err);
                return (vec![0u8; 32], Vec::new(), cost);
            }
        };
        let cost = self.record_account_touch(is_cold, false);
        (hash.0.to_vec(), Vec::new(), cost)
    }

    fn account_code(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 28 {
            return (Vec::new(), Vec::new(), 0);
        }
        let addr = Address::from_slice(&input[..20]);
        let gas_left = u64::from_be_bytes(input[20..28].try_into().unwrap());
        let (code, is_cold) = match self.evm.state_mut().account(&addr).and_then(|mut acc| {
            let is_cold = acc.warm();
            if acc.is_destructed() {
                Ok((Vec::new(), is_cold))
            } else {
                acc.load_code()
                    .map(|c| (c.original_byte_slice().to_vec(), is_cold))
            }
        }) {
            Ok(pair) => pair,
            Err(err) => {
                let cost = self.record_account_touch(false, true);
                self.latch_fatal_error(err);
                return (Vec::new(), Vec::new(), cost);
            }
        };
        let cost = self.record_account_touch(is_cold, true);
        if gas_left < cost {
            return (Vec::new(), Vec::new(), cost);
        }
        (Vec::new(), code, cost)
    }

    fn add_pages(&mut self, input: &[u8]) -> (Vec<u8>, Vec<u8>, u64) {
        if input.len() < 2 {
            return (Vec::new(), Vec::new(), 0);
        }
        let new_pages = u16::from_be_bytes([input[0], input[1]]);
        let open = self.evm.ext().exec.stylus_pages_open();
        let ever = self.evm.ext().exec.stylus_pages_ever();
        let new_open = open.saturating_add(new_pages);
        self.evm.ext_mut().exec.set_stylus_pages_open(new_open);
        if self.arbos_version >= ARBOS_PAGE_LIMIT
            && self.page_limit > 0
            && new_open > self.page_limit
        {
            return (Vec::new(), Vec::new(), u64::MAX);
        }
        let cost = memory_gas_cost(new_pages, open, ever, self.free_pages, self.page_gas);
        (Vec::new(), Vec::new(), cost)
    }
}
