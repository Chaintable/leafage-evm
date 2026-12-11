use alloy::primitives::{Address, Bytes, B256, U256 as AlloyU256};
use primitive_types::{H160, U256};
use crate::api_impl::evm2::types::{ExecutionResult, HaltReason, Output, ResultGas, SuccessReason};
use crate::api_impl::zksync_era::executor::{EraPrecompiles, SimulateEraTransactionResult};
use evm2::evm::DynDatabase;
use evm2::interpreter::InstrStop;
use std::collections::HashMap;
use zksync_vm2::{
    ExecutionEnd, Program, Settings, StorageInterface, StorageSlot, VirtualMachine, World,
};
use zksync_vm2::precompiles::Precompiles;

#[derive(Debug, Default)]

pub struct EraStorageWorld<DB, T = ()> {
    db: DB,
    program_cache: HashMap<U256, Program<T, Self>>,
    precompiles: EraPrecompiles,
    expected_caller: Option<H160>,
    add_caller_balance: bool,
}

impl<DB: DynDatabase, T> EraStorageWorld<DB, T> {
    pub fn new(db: DB) -> Self {
        Self {
            db,
            program_cache: HashMap::new(),
            precompiles: EraPrecompiles::default(),
            expected_caller: None,
            add_caller_balance: true,
        }
    }

    pub fn set_expected_caller(&mut self, caller: H160) {
        self.expected_caller = Some(caller);
        self.precompiles.expected_caller = Some(caller);
    }

    pub fn set_add_caller_balance(&mut self, add: bool) {
        self.add_caller_balance = add;
    }
}

impl<DB: DynDatabase, T> StorageInterface for EraStorageWorld<DB, T> {
    fn read_storage(&mut self, contract: H160, key: U256) -> StorageSlot {
        let value = self.read_storage_value(contract, key);
        StorageSlot {
            value,
            is_write_initial: value.is_zero(),
        }
    }

    fn read_storage_value(&mut self, contract: H160, key: U256) -> U256 {
        use super::bootloader::constants::L2_BASE_TOKEN_ADDRESS;
        let address = Address::from_slice(contract.as_bytes());
        let mut key_bytes = [0u8; 32];
        key.to_big_endian(&mut key_bytes);
        let index = AlloyU256::from_be_bytes(key_bytes);

        let val = match self.db.get_storage(&address, &index) {
            Ok(val) => {
                let out_bytes = val.to_be_bytes::<32>();
                U256::from_big_endian(&out_bytes)
            }
            Err(_) => U256::zero(),
        };

        if contract == L2_BASE_TOKEN_ADDRESS && self.add_caller_balance {
            if let Some(caller) = self.expected_caller {
                if key == super::bootloader::constants::eth_balance_storage_key(caller) {
                    return val.saturating_add(U256::from(10u128.pow(25)));
                }
            }
        }

        val
    }

    fn cost_of_writing_storage(&mut self, slot: StorageSlot, new_value: U256) -> u32 {
        super::bootloader::pubdata::cost_of_writing_storage(
            slot.value,
            slot.is_write_initial,
            new_value,
        )
    }

    fn is_free_storage_slot(&self, contract: &H160, key: &U256) -> bool {
        use super::bootloader::constants::{
            bootloader_balance_key, L2_BASE_TOKEN_ADDRESS, SYSTEM_CONTEXT_ADDRESS,
        };
        if contract == &SYSTEM_CONTEXT_ADDRESS {
            return true;
        }
        if contract == &L2_BASE_TOKEN_ADDRESS {
            return key == &bootloader_balance_key();
        }
        false
    }
}

impl<DB: DynDatabase, T: zksync_vm2::interface::Tracer> World<T> for EraStorageWorld<DB, T> {
    fn decommit(&mut self, hash: U256) -> Program<T, Self> {
        if let Some(prog) = self.program_cache.get(&hash) {
            return prog.clone();
        }
        let code = self.decommit_code(hash);
        let prog = Program::new(&code, false);
        self.program_cache.insert(hash, prog.clone());
        prog
    }

    fn decommit_code(&mut self, hash: U256) -> Vec<u8> {
        use super::bootloader::artifacts::{
            default_aa_hash_u256, evm_emulator_hash_u256, fee_estimate_hash_u256,
            playground_batch_hash_u256, DEFAULT_AA_BYTECODE, EVM_EMULATOR_BYTECODE,
            FEE_ESTIMATE_BYTECODE, PLAYGROUND_BATCH_BYTECODE,
        };
        if hash == fee_estimate_hash_u256() {
            return FEE_ESTIMATE_BYTECODE.to_vec();
        }
        if hash == playground_batch_hash_u256() {
            return PLAYGROUND_BATCH_BYTECODE.to_vec();
        }
        if hash == default_aa_hash_u256() {
            return DEFAULT_AA_BYTECODE.to_vec();
        }
        if hash == evm_emulator_hash_u256() {
            return EVM_EMULATOR_BYTECODE.to_vec();
        }

        let mut hash_bytes = [0u8; 32];
        hash.to_big_endian(&mut hash_bytes);
        let code_hash = B256::from(hash_bytes);

        match self.db.get_code_by_hash(&code_hash) {
            Ok(code) => code.original_bytes().to_vec(),
            Err(_) => vec![],
        }
    }

    fn precompiles(&self) -> &impl Precompiles {
        &self.precompiles
    }
}

pub fn estimate_era_gas<DB: DynDatabase>(
    db: &mut DB,
    caller: Address,
    to: Option<Address>,
    data: &[u8],
    value: AlloyU256,
    block_number: u64,
    block_timestamp: u64,
    block_hash: Option<alloy::primitives::B256>,
    base_fee: u64,
    gas_per_pubdata_byte: u64,
    cancel_token: tokio_util::sync::CancellationToken,
) -> Result<u64, String> {
    use super::bootloader::{
        constants::{
            BOOTLOADER_ADDRESS, DEFAULT_GAS_PER_PUBDATA, DEFAULT_L2_BASE_FEE, EIP_712_TX_TYPE,
            MAX_GAS_PER_PUBDATA_BYTE, MAX_L2_TX_GAS_LIMIT,
        },
        BootloaderEnv, GasEstimator, TransactionData, TxExecutionMode,
    };

    let caller_h160 = H160::from_slice(caller.as_slice());
    let to_h160 = to.map(|a| H160::from_slice(a.as_slice()));
    let val_bytes = value.to_be_bytes::<32>();
    let value_u256 = U256::from_big_endian(&val_bytes);

    let sys_ctx = Address::from_slice(super::bootloader::constants::SYSTEM_CONTEXT_ADDRESS.as_bytes());

    let gas_per_pubdata_byte = if gas_per_pubdata_byte == 0 {
        let s271: u64 = db
            .get_storage(&sys_ctx, &AlloyU256::from(271))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(0);
        if s271 > 0 {
            s271
        } else {
            DEFAULT_GAS_PER_PUBDATA
        }
    } else {
        gas_per_pubdata_byte
    };

    let base_fee = if base_fee == 0 {
        let s6: u64 = db
            .get_storage(&sys_ctx, &AlloyU256::from(6))
            .unwrap_or_default()
            .try_into()
            .unwrap_or(0);
        if s6 > 0 {
            s6
        } else {
            DEFAULT_L2_BASE_FEE
        }
    } else {
        base_fee
    };

    let fair_l2_gas_price = base_fee;
    let fair_pubdata_price = gas_per_pubdata_byte * fair_l2_gas_price;

    // The MediumInterop bootloader takes the settlement layer from the fee
    // params; the simulate path reads it from SystemContext slot 273.
    let settlement_layer: u64 = db
        .get_storage(&sys_ctx, &AlloyU256::from(273))
        .unwrap_or_default()
        .try_into()
        .unwrap_or(0);
    let settlement_layer = if settlement_layer > 0 { settlement_layer } else { 1 };

    let (sim_block_number, sim_block_timestamp, prev_block_hash) = {
        let slot9 = db.get_storage(&sys_ctx, &AlloyU256::from(9)).unwrap_or_default();
        let s9_bytes = slot9.to_be_bytes::<32>();
        let num_u128 = u128::from_be_bytes(s9_bytes[0..16].try_into().unwrap());
        let ts_u128 = u128::from_be_bytes(s9_bytes[16..32].try_into().unwrap());

        if num_u128 > 0 {
            use tiny_keccak::{Hasher, Keccak};
            let rolling_hash = db.get_storage(&sys_ctx, &AlloyU256::from(10)).unwrap_or_default();
            let prev_slot = 11 + (num_u128.saturating_sub(1) % 257);
            let prev_l2_hash = db.get_storage(&sys_ctx, &AlloyU256::from(prev_slot)).unwrap_or_default();

            let mut digest = [0u8; 128];
            primitive_types::U256::from(num_u128).to_big_endian(&mut digest[0..32]);
            primitive_types::U256::from(ts_u128).to_big_endian(&mut digest[32..64]);
            digest[64..96].copy_from_slice(&prev_l2_hash.to_be_bytes::<32>());
            digest[96..128].copy_from_slice(&rolling_hash.to_be_bytes::<32>());

            let mut hasher = Keccak::v256();
            hasher.update(&digest);
            let mut expected_hash = [0u8; 32];
            hasher.finalize(&mut expected_hash);

            (
                (num_u128 + 1) as u64,
                (ts_u128 + 1) as u64,
                primitive_types::H256(expected_hash),
            )
        } else if block_number <= 1 {
            // Legacy L2 block 0 hash: keccak256(uint32(0))
            (
                1,
                1,
                primitive_types::H256([
                    0xe8, 0xe7, 0x76, 0x26, 0x58, 0x6f, 0x73, 0xb9, 0x55, 0x36, 0x4c, 0x7b, 0x4b,
                    0xbf, 0x0b, 0xb7, 0xf7, 0x68, 0x5e, 0xbd, 0x40, 0xe8, 0x52, 0xb1, 0x64, 0x63,
                    0x3a, 0x4a, 0xcb, 0xd3, 0x24, 0x4c,
                ]),
            )
        } else {
            let prev_hash = block_hash
                .map(|h| primitive_types::H256::from_slice(h.as_slice()))
                .unwrap_or(primitive_types::H256::zero());
            (
                block_number + 1,
                block_timestamp + 1,
                prev_hash,
            )
        }
    };

    let env = BootloaderEnv {
        block_number: sim_block_number,
        block_timestamp: sim_block_timestamp,
        prev_block_hash,
        fee_account: BOOTLOADER_ADDRESS,
        fair_pubdata_price,
        fair_l2_gas_price,
        base_fee,
        execution_mode: TxExecutionMode::EstimateFee,
    };

    let signature = {
        let mut sig = vec![0u8; 65];
        sig[64] = 27;
        sig
    };

    let nonce = match db.get_account(&caller) {
        Ok(Some(account)) => U256::from(account.nonce),
        _ => U256::zero(),
    };

    let should_deploy_contract = if to_h160.is_none() {
        U256::one()
    } else {
        U256::zero()
    };

    let tx = TransactionData {
        tx_type: 0,
        from: caller_h160,
        to: to_h160,
        gas_limit: U256::from(MAX_L2_TX_GAS_LIMIT),
        pubdata_price_limit: U256::from(MAX_GAS_PER_PUBDATA_BYTE),
        max_fee_per_gas: U256::from(base_fee),
        max_priority_fee_per_gas: U256::from(base_fee),
        paymaster: H160::zero(),
        nonce,
        value: value_u256,
        reserved: [
            U256::zero(),
            should_deploy_contract,
            U256::zero(),
            U256::zero(),
        ],
        data: data.to_vec(),
        signature,
        factory_deps: Vec::new(),
        paymaster_input: Vec::new(),
        reserved_dynamic: Vec::new(),
    };

    let acceptable_overestimation = 1000;
    let mut estimator = GasEstimator::new(
        db,
        tx,
        env,
        gas_per_pubdata_byte,
        acceptable_overestimation,
        settlement_layer,
        cancel_token,
    );

    estimator.estimate()
}

pub fn simulate_era_transaction<DB: DynDatabase>(
    mut db: DB,
    caller: Address,
    to: Option<Address>,
    data: &[u8],
    value: AlloyU256,
    gas_limit: Option<u64>,
    nonce: Option<u64>,
    transaction_type: Option<u8>,
    max_fee_per_gas: Option<u128>,
    gas_price: Option<u128>,
    block_number: u64,
    block_timestamp: u64,
    prev_block_hash: primitive_types::H256,
    base_fee: u64,
    gas_per_pubdata_byte: u64,
    settlement_layer: u64,
    tx_hash: alloy::primitives::B256,
    _cancel_token: tokio_util::sync::CancellationToken,
) -> Result<SimulateEraTransactionResult, String> {
    use super::bootloader::{
        artifacts,
        constants::{
            BATCH_COMPUTATIONAL_GAS_LIMIT, BOOTLOADER_ADDRESS, INITIAL_FRAME_FORMAL_EH_LOCATION,
            MAX_GAS_PER_PUBDATA_BYTE, MAX_L2_TX_GAS_LIMIT, VM_HOOK_ADDRESS,
            RESULT_SUCCESS_FIRST_SLOT, VM_HOOK_PARAMS_START_POSITION,
        },
        hook::VmHook,
        layout::{self, BootloaderEnv, TxExecutionMode},
        tracer::{
            add_trace_log, decode_vm_revert_reason, effective_failed, set_parent_failed,
            to_debank_trace, to_hash, Call, CallType, EraCallTracer,
        },
        TransactionData,
    };
    use zksync_vm2::interface::{CallframeInterface, CallingMode, HeapId, StateInterface};
    use zksync_vm2::{ExecutionEnd, FatPointer, Program, Settings, VirtualMachine};

    let caller_h160 = H160::from_slice(caller.as_slice());
    let to_h160 = to.map(|a| H160::from_slice(a.as_slice()));
    let val_bytes = value.to_be_bytes::<32>();
    let value_u256 = U256::from_big_endian(&val_bytes);

    let fair_l2_gas_price = base_fee;
    let fair_pubdata_price = gas_per_pubdata_byte * fair_l2_gas_price;

    let enforced_base_fee = max_fee_per_gas
        .or(gas_price)
        .and_then(|f| if f == 0 { None } else { Some(f as u64) })
        .unwrap_or(base_fee);

    let env = BootloaderEnv {
        block_number,
        block_timestamp,
        prev_block_hash,
        fee_account: BOOTLOADER_ADDRESS,
        fair_pubdata_price,
        fair_l2_gas_price,
        base_fee: enforced_base_fee,
        execution_mode: TxExecutionMode::EthCall,
    };

    let tx_type = match transaction_type {
        Some(113) => 113,
        Some(2) => 2,
        Some(1) => 1,
        _ => 0,
    };

    let fee_per_gas_u256 = max_fee_per_gas
        .or(gas_price)
        .map(U256::from)
        .unwrap_or_else(|| U256::from(base_fee));

    let gas_limit_u256 = gas_limit
        .map(U256::from)
        .unwrap_or_else(|| U256::from(1u64 << 50));

    let trusted_gas_limit = U256::from(MAX_L2_TX_GAS_LIMIT).min(gas_limit_u256);

    let nonce_u256 = nonce
        .map(U256::from)
        .unwrap_or_else(|| match db.get_account(&caller) {
            Ok(Some(account)) => U256::from(account.nonce),
            _ => U256::zero(),
        });

    let should_deploy_contract = if to_h160.is_none() {
        U256::one()
    } else {
        U256::zero()
    };

    let signature = {
        let mut sig = vec![0u8; 65];
        sig[64] = 27;
        sig
    };

    let tx = TransactionData {
        tx_type,
        from: caller_h160,
        to: to_h160,
        gas_limit: gas_limit_u256,
        pubdata_price_limit: U256::from(MAX_GAS_PER_PUBDATA_BYTE),
        max_fee_per_gas: fee_per_gas_u256,
        max_priority_fee_per_gas: fee_per_gas_u256,
        paymaster: H160::zero(),
        nonce: nonce_u256,
        value: value_u256,
        reserved: [
            U256::zero(),
            should_deploy_contract,
            U256::zero(),
            U256::zero(),
        ],
        data: data.to_vec(),
        signature,
        factory_deps: Vec::new(),
        paymaster_input: Vec::new(),
        reserved_dynamic: Vec::new(),
    };

    let mut world = EraStorageWorld::new(db);
    world.set_expected_caller(caller_h160);
    world.set_add_caller_balance(false);

    let bootloader_code = artifacts::PLAYGROUND_BATCH_BYTECODE;
    let bootloader_program = Program::new(bootloader_code, true);
    let bootloader_gas = BATCH_COMPUTATIONAL_GAS_LIMIT;

    let settings = Settings {
        default_aa_code_hash: artifacts::DEFAULT_AA_CODE_HASH,
        evm_interpreter_code_hash: artifacts::EVM_EMULATOR_CODE_HASH,
        hook_address: VM_HOOK_ADDRESS,
    };

    let mut vm = VirtualMachine::new(
        BOOTLOADER_ADDRESS,
        bootloader_program,
        H160::zero(),
        &[],
        bootloader_gas,
        settings,
    );

    vm.current_frame().set_stack_pointer(0);
    vm.current_frame().set_heap_bound(u32::MAX);
    vm.current_frame().set_aux_heap_bound(u32::MAX);
    vm.current_frame().set_exception_handler(INITIAL_FRAME_FORMAL_EH_LOCATION);

    let memory = layout::build_playground_bootloader_memory(
        &tx,
        &env,
        trusted_gas_limit,
        settlement_layer,
    );
    for (slot, val) in memory {
        let start_addr = (slot as u32) * 32;
        vm.write_heap_u256(HeapId::FIRST, start_addr, val);
    }

    let bootloader_hash = artifacts::playground_batch_hash_u256();
    let mut tracer = EraCallTracer::default();
    vm.manually_decommit(&mut world, &mut tracer, bootloader_hash);

    let mut last_tx_result: Option<ExecutionResult> = None;

    let read_heap_word = |vm: &VirtualMachine<_, _>, slot: usize| -> U256 {
        vm.read_heap_u256(HeapId::FIRST, (slot as u32) * 32)
    };

    let read_bytes_from_heap = |vm: &VirtualMachine<_, _>, fp: FatPointer| -> Vec<u8> {
        if fp.offset > fp.length {
            return Vec::new();
        }
        (fp.start + fp.offset..fp.start + fp.length)
            .map(|addr| vm.read_heap_byte(fp.memory_page, addr))
            .collect()
    };

    let execution_result = loop {
        match vm.run(&mut world, &mut tracer) {
            ExecutionEnd::SuspendedOnHook(raw_hook) => {
                let hook = VmHook::from_raw(raw_hook);
                match hook {
                    VmHook::PostResult => {
                        let result_param =
                            read_heap_word(&vm, VM_HOOK_PARAMS_START_POSITION as usize);
                        let result_success = !result_param.is_zero();
                        let value =
                            read_heap_word(&vm, (VM_HOOK_PARAMS_START_POSITION + 1) as usize);
                        let fp = FatPointer::from(value);
                        let return_data = read_bytes_from_heap(&vm, fp);

                        last_tx_result = Some(if result_success {
                            ExecutionResult::Success {
                                reason: SuccessReason::Return,
                                gas: ResultGas::default(),
                                logs: vec![],
                                output: Output::Call(Bytes::from(return_data)),
                            }
                        } else {
                            ExecutionResult::Revert {
                                gas: ResultGas::default(),
                                logs: vec![],
                                output: Bytes::from(return_data),
                            }
                        });
                    }
                    VmHook::TxHasEnded => {
                        let res = last_tx_result.take().unwrap_or_else(|| {
                            let tx_success =
                                !read_heap_word(&vm, RESULT_SUCCESS_FIRST_SLOT as usize).is_zero();
                            if tx_success {
                                ExecutionResult::Success {
                                    reason: SuccessReason::Return,
                                    gas: ResultGas::default(),
                                    logs: vec![],
                                    output: Output::Call(Bytes::new()),
                                }
                            } else {
                                ExecutionResult::Revert {
                                    gas: ResultGas::default(),
                                    logs: vec![],
                                    output: Bytes::new(),
                                }
                            }
                        });
                        break res;
                    }
                    _ => {}
                }
            }
            ExecutionEnd::ProgramFinished(out) => {
                break ExecutionResult::Success {
                    reason: SuccessReason::Return,
                    gas: ResultGas::default(),
                    logs: vec![],
                    output: Output::Call(Bytes::from(out)),
                };
            }
            ExecutionEnd::Reverted(out) => {
                break ExecutionResult::Revert {
                    gas: ResultGas::default(),
                    logs: vec![],
                    output: Bytes::from(out),
                };
            }
            ExecutionEnd::Panicked => {
                break ExecutionResult::Halt {
                    reason: HaltReason(InstrStop::OpcodeNotFound),
                    gas: ResultGas::default().with_total_gas_spent(gas_limit_u256.as_u64()),
                    logs: vec![],
                };
            }
            ExecutionEnd::StoppedByTracer => {
                break ExecutionResult::Halt {
                    reason: HaltReason(InstrStop::PrecompileError),
                    gas: ResultGas::default().with_total_gas_spent(gas_limit_u256.as_u64()),
                    logs: vec![],
                };
            }
        }
    };

    let gas_remaining = vm.current_frame().gas();
    let computational_gas_used = (bootloader_gas as u64).saturating_sub(gas_remaining as u64);

    let (output_bytes, revert_reason, error_info) = match &execution_result {
        ExecutionResult::Success { output, .. } => (output.clone().into_data().to_vec(), None, None),
        ExecutionResult::Revert { output, .. } => {
            let bytes = output.as_ref();
            let payload = if !bytes.is_empty() { &bytes[1..] } else { bytes };
            let msg = decode_vm_revert_reason(payload);
            (vec![], Some(msg.clone()), Some((1002, msg)))
        }
        ExecutionResult::Halt { reason, .. } => {
            (vec![], None, Some((1000, format!("{:?}", reason))))
        }
    };

    if let Some((code, err)) = error_info {
        return Ok(SimulateEraTransactionResult {
            single_result: leafage_evm_types::DebankSingleSimulateResult {
                traces: Vec::new(),
                events: Vec::new(),
                error_traces: Some(Vec::new()),
                error_events: Some(Vec::new()),
                code,
                err,
                gas_used: computational_gas_used,
            },
            storage_changes: Vec::new(),
        });
    }

    let storage_changes: Vec<((H160, U256), U256)> = vm
        .world_diff()
        .get_storage_changes()
        .map(|(k, v)| (k, v.after))
        .collect();

    let mut first_call = Call {
        r#type: CallType::Call(CallingMode::Normal),
        from: H160::zero(),
        to: BOOTLOADER_ADDRESS,
        gas: tx.gas_limit.as_u64(),
        gas_used: computational_gas_used,
        value: tx.value,
        input: tx.data.clone(),
        output: output_bytes,
        revert_reason,
        calls: tracer.finished_calls,
        ..Default::default()
    };

    first_call.trace_id = to_hash(&[&tx_hash.to_string(), "", "0"]);
    for (idx, subcall) in first_call.calls.iter_mut().enumerate() {
        subcall.pos_in_parent_trace = idx;
    }

    set_parent_failed(&mut first_call, false);

    let root_trace = to_debank_trace(&first_call, tx_hash, vec![]);
    let mut traces = Vec::new();
    let mut error_traces = Vec::new();
    let mut events = Vec::new();
    let mut error_events = Vec::new();
    if effective_failed(&first_call) {
        error_traces.push(root_trace);
    } else {
        traces.push(root_trace);
    }

    add_trace_log(
        tx_hash,
        &mut traces,
        &mut error_traces,
        &mut events,
        &mut error_events,
        vec![],
        &mut first_call,
    );

    for (idx, event) in events.iter_mut().enumerate() {
        event.log_index = Some(idx as u32);
    }

    Ok(SimulateEraTransactionResult {
        single_result: leafage_evm_types::DebankSingleSimulateResult {
            traces,
            events,
            error_traces: Some(error_traces),
            error_events: Some(error_events),
            code: 0,
            err: String::new(),
            gas_used: computational_gas_used,
        },
        storage_changes,
    })
}
