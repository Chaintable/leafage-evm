// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0

//! Sender-preserving CallFrom subcall precompile.

use crate::arc::{
    evm::{Refusal, RefusalCost},
    native::transfer_refusal,
    opcode::{bypass_precompile, refuse_call},
    ArcEvmTypes, ArcHardfork, ArcHardforkFlags,
};
use alloy::{
    primitives::{address, Address, Bytes},
    sol_types::{sol, SolCall},
};
use evm2::{
    bytecode::Bytecode,
    evm::{precompile::PrecompileOutput, DbResult},
    interpreter::{
        gas, op, Gas, GasTracker, Host, InstrStop, Interpreter, Message, MessageExt, MessageKind,
    },
    precompiles::{PrecompileHalt, PrecompileResult},
    Evm, InterpreterRunner, LoadError,
};

pub(crate) const CALL_FROM_ADDRESS: Address = address!("1800000000000000000000000000000000000003");
pub(crate) const MEMO_ADDRESS: Address = address!("5294E9927c3306DcBaDb03fe70b92e01cCede505");
pub(crate) const MULTICALL3_FROM_ADDRESS: Address =
    address!("522fAf9A91c41c443c66765030741e4AaCe147D0");

pub(crate) const ABI_DECODE_BASE_GAS: u64 = 100;
pub(crate) const ABI_ENCODE_BASE_GAS: u64 = 100;

pub(crate) fn abi_decode_gas(data_len: usize) -> u64 {
    let data_len = u64::try_from(data_len).unwrap_or(u64::MAX);
    ABI_DECODE_BASE_GAS.saturating_add(data_len.div_ceil(32).saturating_mul(gas::COPY as u64))
}

pub(crate) fn abi_encode_gas(data_len: usize) -> u64 {
    let data_len = u64::try_from(data_len).unwrap_or(u64::MAX);
    ABI_ENCODE_BASE_GAS.saturating_add(data_len.div_ceil(32).saturating_mul(gas::COPY as u64))
}

sol! {
    interface ICallFrom {
        function callFrom(address sender, address target, bytes calldata data)
            external returns (bool success, bytes memory returnData);
    }
}

const SUBCALL_DISPATCH_COST: u64 = 100;

/// The child call a CallFrom message asks for.
#[derive(Clone, Debug)]
pub(crate) struct SubcallChild {
    pub(crate) sender: Address,
    pub(crate) target: Address,
    pub(crate) data: Bytes,
    pub(crate) gas_limit: u64,
    /// What CallFrom itself spends before the child runs.
    gas_overhead: u64,
    /// The code the child runs and the address it was read from.
    code: Bytecode,
    code_address: Address,
    /// CallFrom cannot pay for loading the target.
    out_of_gas: bool,
}

impl SubcallChild {
    pub(crate) fn decode(input: &[u8], gas_limit: u64) -> Result<Self, String> {
        let decoded = ICallFrom::callFromCall::abi_decode_validate(input)
            .map_err(|error| format!("ABI decode error: callFrom: {error}"))?;
        let gas_overhead = abi_decode_gas(decoded.data.len());
        let available = gas_limit
            .checked_sub(gas_overhead)
            .ok_or_else(|| "insufficient gas: gas limit below ABI decode overhead".to_string())?;
        Ok(Self {
            sender: decoded.sender,
            target: decoded.target,
            data: decoded.data,
            gas_limit: available - available / 64,
            gas_overhead,
            code: Bytecode::default(),
            code_address: decoded.target,
            out_of_gas: false,
        })
    }

    /// Loads the sender and the target's code. Returns false when CallFrom runs out of gas.
    fn load(&mut self, evm: &mut Evm<'_, ArcEvmTypes>, parent_gas_limit: u64) -> DbResult<bool> {
        evm.state_mut().account(&self.sender)?.warm();
        let mut gas = GasTracker::new(parent_gas_limit);
        // `decode` checked that the limit covers it.
        let _ = gas.spend(self.gas_overhead);
        let Some(code) = load_code_metered(evm, self.target, &mut gas)? else {
            return Ok(false);
        };
        self.code = code;
        if let Some(delegate) = self.code.eip7702_address() {
            let Some(code) = load_code_metered(evm, delegate, &mut gas)? else {
                return Ok(false);
            };
            self.code = code;
            self.code_address = delegate;
        }
        self.gas_overhead = gas.spent();
        self.gas_limit = gas.remaining() - gas.remaining() / 64;
        Ok(true)
    }
}

fn load_code_metered(
    evm: &mut Evm<'_, ArcEvmTypes>,
    address: Address,
    gas_counter: &mut GasTracker,
) -> DbResult<Option<Bytecode>> {
    let skip_cold_load = gas_counter.remaining() < gas::COLD_ACCOUNT_ACCESS_COST as u64;
    let mut account = match evm.state_mut().account_with_skip(&address, skip_cold_load) {
        Ok(account) => account,
        Err(LoadError::ColdLoadSkipped) => return Ok(None),
        Err(LoadError::Database(error)) => return Err(error),
    };
    let cost = if account.warm() {
        gas::COLD_ACCOUNT_ACCESS_COST
    } else {
        gas::WARM_STORAGE_READ_COST
    };
    let code = account.load_code()?;
    if gas_counter.try_spend(cost as u64).is_err() {
        return Ok(None);
    }
    Ok(Some(code))
}

/// Whether `message` runs as CallFrom and the active hardforks have it.
pub(crate) fn is_call_from(evm: &Evm<'_, ArcEvmTypes>, message: &Message<ArcEvmTypes>) -> bool {
    let flags: ArcHardforkFlags = evm.config_spec_id();
    message.destination == CALL_FROM_ADDRESS && flags.is_active(ArcHardfork::Zero7)
}

/// Checks a CALL or STATICCALL to CallFrom, and loads the accounts of its child call.
///
/// This runs before the message, outside its checkpoint. Like a normal CALL opcode, account
/// warming survives child failure and CallFrom completion failure.
pub(crate) fn prepare_call_from(
    evm: &mut Evm<'_, ArcEvmTypes>,
    message: &mut Message<ArcEvmTypes>,
) -> DbResult<()> {
    let allowed = message.caller == MEMO_ADDRESS || message.caller == MULTICALL3_FROM_ADDRESS;
    let refusal = if !allowed {
        Some(("unauthorized caller", RefusalCost::Dispatch))
    // CallFrom takes no value, so this only decides which reason is given. Keep the Arc
    // transfer checks in front so future subcall precompiles cannot bypass the blocklist.
    } else if let Some(reason) =
        transfer_refusal(evm, message.caller, message.destination, message.value)?
    {
        Some((reason, RefusalCost::Nothing))
    } else if message.kind != MessageKind::Call {
        Some((
            "subcall precompiles only support CALL scheme",
            RefusalCost::Dispatch,
        ))
    } else if message.is_static() {
        Some((
            "subcall precompiles cannot be invoked in static context",
            RefusalCost::All,
        ))
    } else if !message.value.is_zero() {
        Some((
            "subcall precompiles do not support value transfers",
            RefusalCost::Dispatch,
        ))
    } else {
        None
    };
    if let Some((reason, cost)) = refusal {
        refuse_call(message, reason, cost);
        return Ok(());
    }

    let mut child = match SubcallChild::decode(evm.message_input(message), message.gas_limit) {
        Ok(child) => child,
        Err(reason) => {
            refuse_call(message, &reason, RefusalCost::Dispatch);
            return Ok(());
        }
    };
    if child.sender != message.caller && child.sender != evm.tx_env().origin {
        refuse_call(
            message,
            "sender spoofing requires tx.origin as sender",
            RefusalCost::Dispatch,
        );
        return Ok(());
    }
    child.out_of_gas = !child.load(evm, message.gas_limit)?;
    message.ext.subcall = Some(Box::new(child));
    Ok(())
}

/// Runs the child call that [`prepare_call_from`] loaded and charges CallFrom for it.
pub(crate) fn run_call_from(
    evm: &mut Evm<'_, ArcEvmTypes>,
    message: &Message<ArcEvmTypes>,
    gas_counter: &mut GasTracker,
    _hardfork_flags: ArcHardforkFlags,
) -> PrecompileResult {
    let Some(child) = &message.ext.subcall else {
        return Err("CallFrom message was not prepared".into());
    };
    if child.out_of_gas {
        return Err(PrecompileHalt::OutOfGas.into());
    }

    let mut child_message: Message<ArcEvmTypes> = MessageExt {
        kind: MessageKind::Call,
        depth: message.depth.saturating_add(1),
        gas_limit: child.gas_limit,
        caller: child.sender,
        destination: child.target,
        call_target: child.target,
        code: child.code.clone(),
        code_address: child.code_address,
        input: child.data.clone().into(),
        ..MessageExt::default()
    };
    child_message.ext.is_subcall_child = true;
    // CallFrom does not intercept its own child: that runs the code stored at the address.
    if is_call_from(evm, &child_message) {
        bypass_precompile(&mut child_message);
    }

    evm.ext_mut().subcall_gas_left = None;
    let result = Host::execute_message(evm, &mut child_message)?;
    let gas_left = evm.ext_mut().subcall_gas_left.take();

    // A halted child costs CallFrom all its gas. What the child had left only decides whether
    // CallFrom can still pay for encoding the result: if so its caller sees `(false, "")`,
    // otherwise CallFrom itself runs out of gas.
    let child_gas_spent = match result.stop {
        InstrStop::OutOfGas | InstrStop::PrecompileOOG | InstrStop::PrecompileError => {
            child.gas_limit
        }
        stop if stop.is_halt() => child.gas_limit - gas_left.unwrap_or(child.gas_limit),
        _ => result.gas.spent(),
    };
    let mut gas_used = child
        .gas_overhead
        .saturating_add(child_gas_spent)
        .saturating_add(abi_encode_gas(result.output.len()));
    if result.stop.is_halt() {
        gas_used = gas_used.max(message.gas_limit);
    }
    if gas_counter.spend(gas_used).is_err() {
        return Err(PrecompileHalt::OutOfGas.into());
    }
    if result.is_success() {
        gas_counter.record_refund(result.gas.refunded());
    }
    Ok(PrecompileOutput::new(
        ICallFrom::callFromCall::abi_encode_returns(&ICallFrom::callFromReturn {
            success: result.is_success(),
            returnData: result.output,
        })
        .into(),
    ))
}

/// Notes the gas a CallFrom child has left when it stops.
///
/// The engine only uses runners without an inspector; [`super::super::ArcInspector`] does the
/// same otherwise.
#[derive(Debug)]
pub(crate) struct CallFromRunner;

impl InterpreterRunner<ArcEvmTypes> for CallFromRunner {
    fn run<'frame, 'host>(
        &self,
        interpreter: &mut Interpreter<'frame, 'host, ArcEvmTypes>,
        host: &mut Evm<'host, ArcEvmTypes>,
    ) -> Option<InstrStop> {
        if !interpreter.message().ext.is_subcall_child {
            return None;
        }
        let stop = match interpreter.run(host) {
            Ok(stop) => stop,
            Err(error) => return Some(interpreter.fail(error)),
        };
        let gas_left = gas_left_at_stop(&interpreter.gas(), interpreter.memory().len(), stop, host);
        host.ext_mut().subcall_gas_left = Some(gas_left);
        Some(stop)
    }
}

/// The gas a stopped frame has left, without the memory expansion it could not pay.
///
/// evm2 has already subtracted that cost, wrapping around, while the memory has not grown yet.
fn gas_left_at_stop(
    gas: &Gas,
    memory_len: usize,
    stop: InstrStop,
    evm: &Evm<'_, ArcEvmTypes>,
) -> u64 {
    if !matches!(stop, InstrStop::MemoryOOG | InstrStop::MemoryLimitOOG) {
        return gas.remaining();
    }
    let expansion_cost =
        gas.memory().expansion_cost - evm.version().gas_params.memory_cost(memory_len / 32);
    gas.remaining().wrapping_add(expansion_cost)
}

/// What a frame has left once its current instruction has paid everything it pays before it
/// grows memory.
///
/// Under an inspector the engine clears the gas of a frame that runs out of it before `step_end`,
/// so this is computed before each step.
pub(crate) fn gas_left_before_memory(interpreter: &mut Interpreter<'_, '_, ArcEvmTypes>) -> u64 {
    let opcode = interpreter.opcode();
    let memory_words = interpreter.memory().len() / 32;
    let gas = interpreter.gas().remaining();
    let peek = |n: usize| {
        interpreter
            .stack()
            .peek(n)
            .and_then(|word| usize::try_from(word).ok())
    };
    let (second, third, fourth, fifth) = (peek(1), peek(2), peek(3), peek(4));
    let host = interpreter.host();
    let params = &host.version().gas_params;
    let word_cost = match opcode {
        op::KECCAK256 => second.map(|len| params.keccak256_word_cost(len)),
        op::CALLDATACOPY | op::CODECOPY | op::RETURNDATACOPY => {
            third.map(|len| params.copy_cost(len))
        }
        op::EXTCODECOPY => fourth.map(|len| params.extcodecopy_cost(len)),
        op::MCOPY => third.map(|len| params.mcopy_cost(len)),
        op::LOG0..=op::LOG4 => second.map(|len| params.log_cost(opcode - op::LOG0, len)),
        op::CREATE | op::CREATE2 => third.map(|len| params.initcode_cost(len)),
        _ => None,
    };
    let static_gas = host.execution_config().opcode_config().static_gas(opcode) as u64;
    let gas = gas
        .saturating_sub(static_gas)
        .saturating_sub(word_cost.unwrap_or(0));

    // Calls grow memory twice; a failure of the second one comes after the first was paid.
    let input = match opcode {
        op::CALL | op::CALLCODE => fourth.zip(fifth),
        op::DELEGATECALL | op::STATICCALL => third.zip(fourth),
        _ => None,
    };
    let input_cost = match input {
        Some((offset, len)) if len != 0 => {
            let words = memory_words.max(offset.saturating_add(len).div_ceil(32));
            params.memory_cost(words) - params.memory_cost(memory_words)
        }
        _ => 0,
    };
    gas.checked_sub(input_cost).unwrap_or(gas)
}

/// Applies the cost of a refused frame.
pub(crate) fn charge_refusal(refusal: &Refusal, gas: &mut Gas) {
    match refusal.cost {
        RefusalCost::Nothing => {}
        RefusalCost::Dispatch if gas.remaining() >= SUBCALL_DISPATCH_COST => {
            let _ = gas.spend(SUBCALL_DISPATCH_COST);
        }
        RefusalCost::Dispatch | RefusalCost::All => gas.spend_all(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::{
        native::revert_message,
        test_utils::{
            arc_evm_at, commit, execute, genesis_db, insert_balance, insert_contract, message,
            only_flags, storage, tx, ArcEvm, PRE_ZERO7,
        },
        ArcInspector, ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
    };
    use alloy::{
        consensus::transaction::Recovered,
        primitives::{TxKind, U256},
    };
    use evm2::{
        ethereum::TxEnvelope, evm::InMemoryDB, interpreter::MessageResult, AccountInfo, Inspector,
        TxResult,
    };

    const SOURCE: Address = address!("1000000000000000000000000000000000000001");
    const TARGET: Address = address!("2000000000000000000000000000000000000002");
    const ZERO7: u64 = ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET;

    fn call_from_input(sender: Address, target: Address, data: Bytes) -> Bytes {
        ICallFrom::callFromCall {
            sender,
            target,
            data,
        }
        .abi_encode()
        .into()
    }

    fn decode_output(output: &[u8]) -> ICallFrom::callFromReturn {
        ICallFrom::callFromCall::abi_decode_returns(output).expect("valid CallFrom output")
    }

    fn forwarding_call_code(target: Address) -> Bytes {
        let mut code = vec![
            op::CALLDATASIZE,
            op::PUSH1,
            0,
            op::PUSH1,
            0,
            op::CALLDATACOPY,
            op::PUSH1,
            0,
            op::PUSH1,
            0,
            op::CALLDATASIZE,
            op::PUSH1,
            0,
            op::PUSH1,
            0,
            op::PUSH20,
        ];
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&[
            op::GAS,
            op::CALL,
            op::POP,
            op::RETURNDATASIZE,
            op::PUSH1,
            0,
            op::PUSH1,
            0,
            op::RETURNDATACOPY,
            op::RETURNDATASIZE,
            op::PUSH1,
            0,
            op::RETURN,
        ]);
        code.into()
    }

    fn return_caller_code() -> Bytes {
        Bytes::from_static(&[
            op::CALLER,
            op::PUSH1,
            0,
            op::MSTORE,
            op::PUSH1,
            32,
            op::PUSH1,
            0,
            op::RETURN,
        ])
    }

    /// A call to CallFrom as the CALL opcode builds it.
    fn call_from_message(
        caller: Address,
        sender: Address,
        target: Address,
        data: Bytes,
    ) -> Message<ArcEvmTypes> {
        let input = call_from_input(sender, target, data);
        message(caller, CALL_FROM_ADDRESS, input, U256::ZERO, 100_000)
    }

    fn run_message(message: Message<ArcEvmTypes>) -> MessageResult<ArcEvmTypes> {
        let mut evm = arc_evm_at(ZERO7, genesis_db());
        evm.tx_env_mut().origin = SOURCE;
        execute(&mut evm, message)
    }

    /// Funds `SOURCE` and deploys a Memo that forwards its calldata to CallFrom.
    fn db_with_memo() -> InMemoryDB {
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, 1_000_000);
        insert_contract(
            &mut db,
            MEMO_ADDRESS,
            0,
            forwarding_call_code(CALL_FROM_ADDRESS),
        );
        db
    }

    fn delegate_in_db(db: &mut InMemoryDB, address: Address, delegate: Address) {
        let code = Bytecode::new_eip7702(delegate);
        db.insert_account_info(
            &address,
            AccountInfo {
                nonce: 1,
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );
    }

    fn memo_tx(input: Bytes) -> Recovered<TxEnvelope> {
        let kind = TxKind::Call(MEMO_ADDRESS);
        tx(SOURCE, kind, U256::ZERO, input, 300_000, 0)
    }

    /// The calls and results a tracer sees.
    #[derive(Default)]
    struct CallRecorder {
        calls: Vec<(Message<ArcEvmTypes>, Bytes)>,
        /// In the order the calls end.
        results: Vec<MessageResult<ArcEvmTypes>>,
    }

    impl Inspector<ArcEvmTypes> for CallRecorder {
        fn call(
            &mut self,
            interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
            message: &mut Message<ArcEvmTypes>,
        ) -> Option<MessageResult<ArcEvmTypes>> {
            let input = Bytes::copy_from_slice(interp.host().message_input(message));
            self.calls.push((message.clone(), input));
            None
        }

        fn call_end(
            &mut self,
            _interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
            _message: &Message<ArcEvmTypes>,
            result: &mut MessageResult<ArcEvmTypes>,
        ) {
            self.results.push(result.clone());
        }
    }

    fn inspect(
        evm: &mut ArcEvm,
        tx: &Recovered<TxEnvelope>,
    ) -> (TxResult<ArcEvmTypes>, CallRecorder) {
        let mut inspector = ArcInspector::new(CallRecorder::default());
        let result = evm.transact_with_inspector(tx, &mut inspector).unwrap();
        (result.commit(), inspector.into_inner())
    }

    #[test]
    fn call_from_is_registered_from_zero7() {
        for (flags, active) in [
            (only_flags(false, false), false),
            (only_flags(true, false), true),
        ] {
            let precompile = super::super::arc_precompile(&CALL_FROM_ADDRESS, flags);
            assert_eq!(precompile.is_some(), active);
        }

        // Before Zero7 the call runs like any other; this message has no code.
        let mut evm = arc_evm_at(PRE_ZERO7, genesis_db());
        let call = call_from_message(MEMO_ADDRESS, SOURCE, TARGET, Bytes::new());
        let result = execute(&mut evm, call);
        assert!(result.is_success());
        assert!(result.output.is_empty());
        assert_eq!(result.gas.spent(), 0);
    }

    #[test]
    fn only_memo_and_multicall3_from_may_call() {
        for (caller, allowed) in [
            (MEMO_ADDRESS, true),
            (MULTICALL3_FROM_ADDRESS, true),
            (Address::ZERO, false),
            (SOURCE, false),
        ] {
            let call = call_from_message(caller, SOURCE, TARGET, Bytes::new());
            let result = run_message(call);
            assert_eq!(result.is_success(), allowed, "{caller}");
            if !allowed {
                assert_eq!(result.stop, InstrStop::Revert);
                assert_eq!(result.output, revert_message("unauthorized caller"));
                assert_eq!(result.gas.spent(), SUBCALL_DISPATCH_COST);
            }
        }
    }

    #[test]
    fn gas_is_base_plus_copy_per_word() {
        assert_eq!(gas::COPY, 3);
        for (len, words) in [(0, 0), (1, 1), (32, 1), (33, 2), (64, 2)] {
            assert_eq!(abi_decode_gas(len), ABI_DECODE_BASE_GAS + words * 3);
            assert_eq!(abi_encode_gas(len), ABI_ENCODE_BASE_GAS + words * 3);
        }
    }

    #[test]
    fn decode_reads_child_and_applies_eip150() {
        let data = Bytes::from(vec![0x42; 33]);
        let gas_limit = 100_000;
        let input = call_from_input(SOURCE, TARGET, data.clone());
        let child = SubcallChild::decode(&input, gas_limit).expect("valid CallFrom input");
        let available = gas_limit - abi_decode_gas(data.len());

        assert_eq!(child.gas_overhead, abi_decode_gas(data.len()));
        assert_eq!(child.sender, SOURCE);
        assert_eq!(child.target, TARGET);
        assert_eq!(child.gas_limit, available - available / 64);
        assert_eq!(child.data, data);
    }

    #[test]
    fn decode_rejects_malformed_abi_and_insufficient_gas() {
        let error = SubcallChild::decode(b"bad", 100_000).unwrap_err();
        assert!(error.starts_with("ABI decode error: callFrom: "), "{error}");

        let input = call_from_input(SOURCE, TARGET, Bytes::new());
        let error = SubcallChild::decode(&input, ABI_DECODE_BASE_GAS - 1).unwrap_err();
        assert_eq!(
            error,
            "insufficient gas: gas limit below ABI decode overhead"
        );
    }

    #[test]
    fn output_encodes_child_success_and_revert() {
        // Returns or reverts with one word.
        for (end, success) in [(op::RETURN, true), (op::REVERT, false)] {
            let mut db = genesis_db();
            let code = vec![
                op::PUSH1,
                0xad,
                op::PUSH0,
                op::MSTORE,
                op::PUSH1,
                32,
                op::PUSH0,
                end,
            ];
            insert_contract(&mut db, TARGET, 0, code);
            let mut evm = arc_evm_at(ZERO7, db);
            let mut call = call_from_message(MEMO_ADDRESS, SOURCE, TARGET, Bytes::new());
            call.gas_limit = 50_000;
            evm.tx_env_mut().origin = SOURCE;
            let result = execute(&mut evm, call);

            assert!(result.is_success());
            let output = decode_output(&result.output);
            assert_eq!(output.success, success);
            assert_eq!(output.returnData[..], U256::from(0xad).to_be_bytes::<32>());
            // Cold target, the child's six instructions with one word of memory, ABI coding.
            let child_gas = 3 + 2 + 3 + 3 + 3 + 2;
            assert_eq!(
                result.gas.spent(),
                abi_decode_gas(0) + 2_600 + child_gas + abi_encode_gas(32)
            );
        }
    }

    #[test]
    fn preserves_sender_and_shows_the_child_in_place_of_call_from() {
        let mut db = db_with_memo();
        insert_contract(&mut db, TARGET, 0, return_caller_code());
        let child_data = Bytes::from_static(b"arc-call-from-child");
        let input = call_from_input(SOURCE, TARGET, child_data.clone());

        let mut evm = arc_evm_at(ZERO7, db);
        let (result, recorder) = inspect(&mut evm, &memo_tx(input.clone()));

        assert!(result.is_success());
        let output = decode_output(&result.output);
        assert!(output.success);
        assert_eq!(output.returnData[..], SOURCE.into_word()[..]);

        let [(root, root_input), (child, child_input)] = &recorder.calls[..] else {
            panic!("expected two calls: {:?}", recorder.calls);
        };
        assert_eq!((root.caller, root.destination), (SOURCE, MEMO_ADDRESS));
        assert_eq!((root.depth, root_input), (0, &input));
        assert_eq!((child.caller, child.destination), (SOURCE, TARGET));
        assert_eq!((child.depth, child_input), (1, &child_data));

        let child_result = &recorder.results[0];
        assert_eq!(recorder.results.len(), 2);
        assert_eq!(child_result.stop, InstrStop::Return);
        assert_eq!(child_result.output[..], SOURCE.into_word()[..]);
        assert!(child_result.gas.spent() > 0);
        assert!(child.gas_limit > child_result.gas.spent());
    }

    struct NoSteps;

    impl Inspector<ArcEvmTypes> for NoSteps {
        fn inspector_config(&self) -> evm2::InspectorConfig {
            evm2::InspectorConfig::without_steps()
        }
    }

    #[test]
    fn child_pays_for_initcode_before_create2_misses_its_salt() {
        let mut db = genesis_db();
        insert_balance(&mut db, MEMO_ADDRESS, 1_000_000);
        let code = vec![op::PUSH1, 32, op::PUSH0, op::PUSH0, op::CREATE2];
        insert_contract(&mut db, TARGET, 0, code);
        let input = call_from_input(MEMO_ADDRESS, TARGET, Bytes::new());
        let intrinsic = 21_000
            + input
                .iter()
                .map(|byte| if *byte == 0 { 4 } else { 16 })
                .sum::<u64>();
        // The pushes, one word of initcode and one word of memory.
        let child_cost = 7 + 2 + 3;
        let cost = abi_decode_gas(0)
            + gas::COLD_ACCOUNT_ACCESS_COST as u64
            + child_cost
            + abi_encode_gas(0);

        for (gas, returns) in [(cost - 1, false), (cost, true)] {
            for inspected in [None, Some(true), Some(false)] {
                let mut evm = arc_evm_at(ZERO7, db.clone());
                let kind = TxKind::Call(CALL_FROM_ADDRESS);
                let tx = tx(
                    MEMO_ADDRESS,
                    kind,
                    U256::ZERO,
                    input.clone(),
                    intrinsic + gas,
                    0,
                );
                // With and without an inspector, and with one that asks for no steps itself.
                let result = match inspected {
                    None => commit(&mut evm, &tx),
                    Some(true) => inspect(&mut evm, &tx).0,
                    Some(false) => evm
                        .transact_with_inspector(&tx, &mut ArcInspector::new(NoSteps))
                        .unwrap()
                        .commit(),
                };
                assert_eq!(result.status, returns, "gas {gas}, inspected {inspected:?}");
                if returns {
                    assert!(!decode_output(&result.output).success);
                } else {
                    assert_eq!(result.stop, InstrStop::PrecompileOOG);
                }
            }
        }
    }

    #[test]
    fn code_running_as_call_from_may_not_delegate_calls() {
        // return delegatecall(gas, 4, 0, 0, 0, 0)
        let delegate = [
            &[op::PUSH0, op::PUSH0, op::PUSH0, op::PUSH0, op::PUSH1, 4][..],
            &[op::GAS, op::DELEGATECALL, op::PUSH0, op::MSTORE],
            &[op::PUSH1, 32, op::PUSH0, op::RETURN],
        ]
        .concat();
        for (target, delegated) in [(TARGET, U256::ONE), (CALL_FROM_ADDRESS, U256::ZERO)] {
            let mut db = db_with_memo();
            insert_contract(&mut db, target, 0, delegate.clone());
            let mut evm = arc_evm_at(ZERO7, db);
            let input = call_from_input(MEMO_ADDRESS, target, Bytes::new());
            let result = commit(&mut evm, &memo_tx(input));
            let output = decode_output(&result.output);
            assert!(output.success);
            assert_eq!(
                U256::from_be_slice(&output.returnData),
                delegated,
                "{target}"
            );
        }
    }

    #[test]
    fn trace_shows_the_exact_child_gas_limit() {
        let delegate = Address::repeat_byte(0x82);
        let child_data = Bytes::from_static(b"arc-call-from-child");
        let call_from_gas = 100_000;

        for delegated in [false, true] {
            let mut db = genesis_db();
            insert_balance(&mut db, MEMO_ADDRESS, 1_000_000);
            if delegated {
                delegate_in_db(&mut db, TARGET, delegate);
            }
            let mut evm = arc_evm_at(ZERO7, db);
            // Memo as the sender, so that the transaction's call is the one to CallFrom.
            let input = call_from_input(MEMO_ADDRESS, TARGET, child_data.clone());
            let kind = TxKind::Call(CALL_FROM_ADDRESS);
            let probe = tx(MEMO_ADDRESS, kind, U256::ZERO, input.clone(), 1_000_000, 0);
            let (_, recorder) = inspect(&mut evm, &probe);
            let access_cost = gas::COLD_ACCOUNT_ACCESS_COST as u64 * if delegated { 2 } else { 1 };
            let child_limit = |gas: u64| {
                let remaining = gas - abi_decode_gas(child_data.len()) - access_cost;
                remaining - remaining / 64
            };
            let intrinsic = 21_000
                + input
                    .iter()
                    .map(|byte| if *byte == 0 { 4 } else { 16 })
                    .sum::<u64>();
            assert_eq!(recorder.calls.len(), 1);
            assert_eq!(
                recorder.calls[0].0.gas_limit,
                child_limit(1_000_000 - intrinsic),
                "target and optional EIP-7702 delegate access must be charged before EIP-150"
            );

            // Prepared outside a transaction, where both accounts are cold again.
            let mut call =
                call_from_message(MEMO_ADDRESS, MEMO_ADDRESS, TARGET, child_data.clone());
            prepare_call_from(&mut evm, &mut call).unwrap();
            let child = call.ext.subcall.expect("accepted");
            assert_eq!(child.gas_limit, child_limit(call_from_gas));
        }
    }

    #[test]
    fn executes_eip7702_delegate_code() {
        let delegated = Address::repeat_byte(0x81);
        let delegate = Address::repeat_byte(0x82);
        let mut db = db_with_memo();
        delegate_in_db(&mut db, delegated, delegate);
        insert_contract(&mut db, delegate, 0, return_caller_code());

        let input = call_from_input(SOURCE, delegated, Bytes::from_static(b"delegated-call"));
        let mut evm = arc_evm_at(ZERO7, db);
        let (result, recorder) = inspect(&mut evm, &memo_tx(input));

        assert!(result.is_success());
        let output = decode_output(&result.output);
        assert!(output.success);
        assert_eq!(output.returnData[..], SOURCE.into_word()[..]);
        assert_eq!(recorder.calls.len(), 2);
        assert_eq!(recorder.calls[1].0.destination, delegated);
    }

    #[test]
    fn running_out_of_gas_after_the_child_rolls_it_back_and_shows_it_failed() {
        // Writes storage and grows memory to 64 KiB, burns gas until less than 1,000 is left,
        // then returns the memory, which CallFrom cannot pay to encode.
        let code = [
            &[op::PUSH1, 1, op::PUSH0, op::SSTORE][..],
            &[op::PUSH0, op::PUSH2, 0xff, 0xe0, op::MSTORE],
            &[op::JUMPDEST, op::GAS, op::PUSH2, 0x03, 0xe8, op::LT],
            &[op::PUSH1, 9, op::JUMPI],
            &[op::PUSH3, 1, 0, 0, op::PUSH0, op::RETURN],
        ]
        .concat();
        let mut db = db_with_memo();
        insert_contract(&mut db, TARGET, 0, code);
        let tx = memo_tx(call_from_input(SOURCE, TARGET, Bytes::new()));

        let mut evm = arc_evm_at(ZERO7, db.clone());
        let (inspected, recorder) = inspect(&mut evm, &tx);
        assert!(inspected.is_success(), "the wrapper catches the failure");
        assert!(inspected.output.is_empty());
        assert_eq!(storage(&mut evm, TARGET, U256::ZERO), U256::ZERO);

        let child = &recorder.results[0];
        assert_eq!(recorder.results.len(), 2);
        assert!(child.stop.is_halt());
        assert_eq!(child.output.len(), 0x10000);

        let mut evm = arc_evm_at(ZERO7, db);
        assert_eq!(commit(&mut evm, &tx), inspected);
        assert_eq!(storage(&mut evm, TARGET, U256::ZERO), U256::ZERO);
    }

    #[test]
    fn enforces_dispatch_rules_and_exact_overhead() {
        let valid = || call_from_message(MEMO_ADDRESS, SOURCE, TARGET, Bytes::new());

        let mut wrong_scheme = valid();
        wrong_scheme.kind = MessageKind::StaticCall;
        let result = run_message(wrong_scheme);
        assert_eq!(
            result.output,
            revert_message("subcall precompiles only support CALL scheme")
        );
        assert_eq!(result.gas.spent(), SUBCALL_DISPATCH_COST);

        let mut static_call = valid();
        static_call.caller_is_static = true;
        let result = run_message(static_call);
        assert_eq!(
            result.output,
            revert_message("subcall precompiles cannot be invoked in static context")
        );
        assert_eq!(result.gas.spent(), 100_000);

        let mut with_value = valid();
        with_value.value = U256::ONE;
        let result = run_message(with_value);
        assert_eq!(
            result.output,
            revert_message("subcall precompiles do not support value transfers")
        );
        assert_eq!(result.gas.spent(), SUBCALL_DISPATCH_COST);

        let spoofed = Address::repeat_byte(0x99);
        let result = run_message(call_from_message(
            MEMO_ADDRESS,
            spoofed,
            TARGET,
            Bytes::new(),
        ));
        assert_eq!(
            result.output,
            revert_message("sender spoofing requires tx.origin as sender")
        );
        assert_eq!(result.gas.spent(), SUBCALL_DISPATCH_COST);

        let result = run_message(valid());
        assert!(result.is_success());
        assert_eq!(result.gas.spent(), 2_800);
        let output = decode_output(&result.output);
        assert!(output.success);
        assert!(output.returnData.is_empty());

        // CallFrom does not intercept its own child, which runs the code at the address.
        let mut evm = arc_evm_at(ZERO7, InMemoryDB::default());
        evm.tx_env_mut().origin = SOURCE;
        let call = call_from_message(MEMO_ADDRESS, SOURCE, CALL_FROM_ADDRESS, Bytes::new());
        let result = execute(&mut evm, call);
        let output = decode_output(&result.output);
        assert!(output.success);
        assert!(output.returnData.is_empty());
    }
}
