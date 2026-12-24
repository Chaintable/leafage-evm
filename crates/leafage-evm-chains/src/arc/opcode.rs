use super::{
    evm::{Refusal, RefusalCost},
    native::{
        eip7708_transfer_log, is_address_blocklisted, revert_message, transfer_refusal,
        ERR_BLOCKED_ADDRESS, ERR_SELFDESTRUCTED_BALANCE_INCREASED, ERR_ZERO_ADDRESS,
    },
    precompile::call_from::{charge_refusal, is_call_from, prepare_call_from, CALL_FROM_ADDRESS},
    ArcEvmTypes,
};
use crate::arc::{ArcHardfork, ArcHardforkFlags};
use alloy::primitives::{Address, Bytes, U256};
use evm2::{
    bytecode::Bytecode,
    evm::DbResult,
    interpreter::{
        instructions::{call_with, create_with, selfdestruct},
        private::{split_gas_state, Instruction, InstructionFlags},
        Gas, InstrStop, InterpreterState, Message, MessageKind, Pc, Result, StackMut,
    },
    Evm, ExecutionError, LoadError,
};
use evm2_macros::instruction;

/// Static gas of Arc's SELFDESTRUCT, installed into the opcode table with the instruction.
pub(crate) const ARC_SELFDESTRUCT_STATIC_GAS: u16 = 5_000;

/// The only opcode in the code of a refused call. Unassigned on Ethereum, and it stays an
/// unknown opcode in every other frame.
pub(crate) const REFUSED_OPCODE: u8 = 0x0c;

/// Not a precompile, so a message with this call target runs its code.
const NOT_A_PRECOMPILE: Address = Address::ZERO;

/// Makes `message` run its code even though a precompile is registered at its call target.
pub(crate) fn bypass_precompile(message: &mut Message<ArcEvmTypes>) {
    message.ext.requested_call_target = Some(core::mem::replace(
        &mut message.call_target,
        NOT_A_PRECOMPILE,
    ));
}

/// Makes a call revert with `reason` instead of executing. Its caller keeps running.
pub(crate) fn refuse_call(message: &mut Message<ArcEvmTypes>, reason: &str, cost: RefusalCost) {
    message.ext.refusal = Some(Box::new(Refusal {
        output: revert_message(reason),
        cost,
    }));
    // The engine transfers value and looks for a precompile before it runs code.
    message.ext.requested_value = Some(core::mem::take(&mut message.value));
    bypass_precompile(message);
    message.code = Bytecode::new_legacy(Bytes::from_static(&[REFUSED_OPCODE]));
}

/// Arc's checks of a CALL or STATICCALL message, also run on a transaction's first message.
///
/// This runs before the message, outside its checkpoint: what it warms stays warm.
pub(crate) fn before_call(
    evm: &mut Evm<'_, ArcEvmTypes>,
    message: &mut Message<ArcEvmTypes>,
) -> DbResult<()> {
    if is_call_from(evm, message) {
        return prepare_call_from(evm, message);
    }
    if message.kind != MessageKind::Call {
        return Ok(());
    }
    if let Some(reason) = transfer_refusal(evm, message.caller, message.destination, message.value)?
    {
        refuse_call(message, reason, RefusalCost::Nothing);
    }
    Ok(())
}

fn call_inner(
    stack: StackMut<'_>,
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArcEvmTypes>,
    kind: MessageKind,
) -> Result {
    call_with(
        stack,
        gas,
        state,
        kind,
        |_, state, message| {
            before_call(state.host(), message)
                .map_err(|error| state.fail(ExecutionError::from(error)))
        },
        |_, _, _, _| Ok(()),
    )
}

#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn arc_call(cx: _) -> Result {
    // The Arc node checks this before it looks for the four memory operands.
    if cx.state.is_static()
        && stack
            .peekn::<3>()
            .is_some_and(|[_, _, value]| !value.is_zero())
    {
        return Err(InstrStop::CallNotAllowedInsideStatic);
    }
    call_inner(stack, cx.gas, cx.state, MessageKind::Call)
}

#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn arc_staticcall(cx: _) -> Result {
    call_inner(stack, cx.gas, cx.state, MessageKind::StaticCall)
}

/// CALLCODE and DELEGATECALL do not reach CallFrom: they run the code stored at its address.
/// Code that runs as CallFrom, as the child of CallFrom itself can, may not use them at all.
fn delegated_call_inner(
    stack: StackMut<'_>,
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArcEvmTypes>,
    kind: MessageKind,
) -> Result {
    call_with(
        stack,
        gas,
        state,
        kind,
        |_, state, message| {
            if is_call_from(state.host(), message) {
                return before_call(state.host(), message)
                    .map_err(|error| state.fail(ExecutionError::from(error)));
            }
            if message.call_target == CALL_FROM_ADDRESS {
                bypass_precompile(message);
            }
            Ok(())
        },
        |_, _, _, _| Ok(()),
    )
}

#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn arc_callcode(cx: _) -> Result {
    delegated_call_inner(stack, cx.gas, cx.state, MessageKind::CallCode)
}

#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn arc_delegatecall(cx: _) -> Result {
    delegated_call_inner(stack, cx.gas, cx.state, MessageKind::DelegateCall)
}

/// The body of a refused call.
#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble, dynamic_gas)]
pub(crate) fn refused(cx: _) -> Result {
    let _ = &stack;
    let Some(refusal) = &cx.state.message().ext.refusal else {
        return Err(InstrStop::OpcodeNotFound);
    };
    charge_refusal(refusal, cx.gas);
    revert_with(cx.state, &refusal.output)
}

/// CREATE2 without a salt on the stack.
///
/// The Arc node pays for the initcode before it looks for the salt. The gas this leaves decides
/// whether CallFrom can still return the failure of its child.
#[cold]
fn create2_without_salt(
    [_, offset, len]: [U256; 3],
    gas: &mut Gas,
    state: &mut InterpreterState<'_, '_, ArcEvmTypes>,
) -> Result {
    let to_usize = |word: U256| usize::try_from(word).map_err(|_| InstrStop::InvalidOperandOOG);
    let len = to_usize(len)?;
    if len != 0 {
        if len > state.version().max_initcode_size {
            return Err(InstrStop::CreateInitCodeSizeLimit);
        }
        gas.spend(state.gas_params().initcode_cost(len))?;
        state.resize_memory(gas, to_usize(offset)?, len)?;
    }
    Err(InstrStop::StackUnderflow)
}

#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble, hooked)]
pub(crate) fn arc_create<const IS_CREATE2: bool>(cx: _) -> Result {
    if IS_CREATE2 && stack.len() == 3 && !cx.state.is_static() {
        if let Some(operands) = stack.peekn::<3>() {
            return create2_without_salt(operands, cx.gas, cx.state);
        }
    }
    let mut refusal_output = None;
    create_with(
        stack,
        cx.gas,
        cx.state,
        IS_CREATE2,
        |_, state, message| {
            let reason = transfer_refusal(
                state.host(),
                message.caller,
                message.destination,
                message.value,
            )
            .map_err(|error| state.fail(ExecutionError::from(error)))?;
            if let Some(reason) = reason {
                let output = revert_message(reason);
                refusal_output = Some(output.clone());
                message.ext.refusal = Some(Box::new(Refusal {
                    output,
                    cost: RefusalCost::Nothing,
                }));
                // The engine rejects a creation that is too deep with all its gas, before it
                // increments the creator's nonce.
                message.ext.requested_depth =
                    Some(core::mem::replace(&mut message.depth, u16::MAX));
            }
            Ok(())
        },
        |_, _, _, _| Ok(()),
    )?;
    if let Some(output) = refusal_output {
        *cx.state.return_data_mut() = output;
    }
    Ok(())
}

/// An opcode of a later Ethereum upgrade. The Arc node charges its static gas before it halts.
#[instruction(EvmTypes = ArcEvmTypes, no_stack_preamble)]
pub(crate) fn not_activated(cx: _) -> Result {
    let _ = (&stack, &cx);
    Err(InstrStop::NotActivated)
}

/// SELFDESTRUCT with Arc's transfer checks in front of the Ethereum instruction.
#[allow(missing_debug_implementations)]
pub(crate) struct ArcSelfdestruct;

impl Instruction<ArcEvmTypes> for ArcSelfdestruct {
    const FLAGS: InstructionFlags = InstructionFlags::DYNAMIC_GAS;

    fn execute(
        pc: &mut Pc,
        stack: StackMut<'_>,
        state: &mut InterpreterState<'_, '_, ArcEvmTypes>,
    ) -> Result {
        if state.is_static() {
            return Err(InstrStop::StateChangeDuringStaticCall);
        }
        let Some([target]) = stack.peekn::<1>() else {
            return Err(InstrStop::StackUnderflow);
        };
        let target = Address::from_word(target.into());
        let source = state.message().destination;
        let cold_load_gas = state.gas_params().selfdestruct_cold_cost();
        // SAFETY: the reference to the gas ends with this statement.
        let gas_remaining = unsafe { split_gas_state(state) }.0.remaining();
        let skip_cold_load = gas_remaining < cold_load_gas;

        match check_accounts(state.host(), source, target, skip_cold_load) {
            Ok(None) => {}
            Ok(Some(SelfdestructRefusal::WithoutReason)) => return Err(InstrStop::Revert),
            Ok(Some(SelfdestructRefusal::Reason(reason))) => {
                return revert_with(state, &revert_message(reason));
            }
            Err(LoadError::ColdLoadSkipped) => return Err(InstrStop::OutOfGas),
            Err(LoadError::Database(error)) => {
                return Err(state.fail(ExecutionError::from(error)));
            }
        }

        // From Zero5 on the engine emits the EIP-7708 log. Arc logs this transfer before it too.
        let flags: ArcHardforkFlags = state.host().config_spec_id();
        let log = if flags.is_active(ArcHardfork::Zero5) {
            None
        } else {
            let balance = state
                .host()
                .state_mut()
                .account(&source)
                .map(|account| account.balance());
            match balance {
                Ok(balance) if !balance.is_zero() => {
                    Some(eip7708_transfer_log(source, target, balance))
                }
                Ok(_) => None,
                Err(error) => return Err(state.fail(ExecutionError::from(error))),
            }
        };
        let result =
            <selfdestruct<ArcEvmTypes> as Instruction<ArcEvmTypes>>::execute(pc, stack, state);
        if let (Err(InstrStop::SelfDestruct), Some(log)) = (result, log) {
            state.host().log(log);
        }
        result
    }
}

enum SelfdestructRefusal {
    WithoutReason,
    Reason(&'static str),
}

/// Why Arc refuses a SELFDESTRUCT, or `None` if it may proceed.
fn check_accounts(
    evm: &mut Evm<'_, ArcEvmTypes>,
    source: Address,
    target: Address,
    skip_cold_load: bool,
) -> core::result::Result<Option<SelfdestructRefusal>, LoadError> {
    let flags: ArcHardforkFlags = evm.config_spec_id();
    if evm.state_mut().account(&source)?.balance().is_zero() {
        return Ok(None);
    }
    if target.is_zero() {
        return Ok(Some(SelfdestructRefusal::Reason(ERR_ZERO_ADDRESS)));
    }
    if source == target {
        return Ok(Some(SelfdestructRefusal::WithoutReason));
    }
    for address in [target, source] {
        if is_address_blocklisted(evm, address)? {
            return Ok(Some(SelfdestructRefusal::Reason(ERR_BLOCKED_ADDRESS)));
        }
    }

    // Only peek at the target: the Ethereum instruction charges for a cold one and warms it.
    let transaction_warmth = flags.is_active(ArcHardfork::Zero8);
    if !transaction_warmth
        && skip_cold_load
        && !evm.ext().selfdestruct_warm_addresses.is_warm(&target)
    {
        return Err(LoadError::ColdLoadSkipped);
    }
    let target_account = evm
        .state_mut()
        .account_with_skip(&target, transaction_warmth && skip_cold_load)?;
    if target_account.is_destructed() {
        return Ok(Some(SelfdestructRefusal::Reason(
            ERR_SELFDESTRUCTED_BALANCE_INCREASED,
        )));
    }
    Ok(None)
}

/// Reverts the frame with `output`.
fn revert_with(state: &mut InterpreterState<'_, '_, ArcEvmTypes>, output: &[u8]) -> Result {
    // Instructions return data through memory. The frame ends here, so the growth is free.
    let len = state.memory().len().max(output.len().next_multiple_of(32));
    state.memory().resize(0, len)?;
    state.memory().set(0, output);
    state.set_output(0..output.len() as u32);
    Err(InstrStop::Revert)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::{
        native::blocklist_storage_slot,
        precompile::NATIVE_COIN_CONTROL_ADDRESS,
        test_utils::{
            arc_evm_at, balance, block_env, call_tx, evm_with, execute, genesis_db, insert_balance,
            insert_contract, is_slot_warm, message, only_flags, ArcEvm, PRE_ZERO7,
        },
    };
    use alloy::primitives::{address, B256};
    use evm2::{
        evm::{Database, Db, DynDatabase, InMemoryDB},
        interpreter::{op, MessageResult},
        registry::HandlerError,
        AccountInfo, EvmFeatures,
    };
    use std::{cell::RefCell, error::Error, fmt, rc::Rc};

    const SOURCE: Address = address!("1000000000000000000000000000000000000001");
    const TARGET: Address = address!("2000000000000000000000000000000000000002");
    const STATIC_GAS_COST: u64 = ARC_SELFDESTRUCT_STATIC_GAS as u64;
    /// PUSH20 of the target.
    const PUSH_GAS: u64 = 3;
    const PLENTY: u64 = 1_000_000;

    fn selfdestruct_code(target: Address) -> Bytes {
        let mut code = vec![op::PUSH20];
        code.extend_from_slice(target.as_slice());
        code.push(op::SELFDESTRUCT);
        code.into()
    }

    /// Runs SELFDESTRUCT(target) in a call to `source` that has `gas_limit` for it.
    fn simulate(
        evm: &mut ArcEvm,
        source: Address,
        target: Address,
        gas_limit: u64,
    ) -> (MessageResult<ArcEvmTypes>, u64) {
        let mut message = message(
            source,
            source,
            Bytes::new(),
            U256::ZERO,
            gas_limit + PUSH_GAS,
        );
        message.code = Bytecode::new_raw(selfdestruct_code(target));
        let result = execute(evm, message);
        let spent = result.gas.spent() - PUSH_GAS;
        (result, spent)
    }

    /// No Arc hardfork is active, so SELFDESTRUCT logs its transfer itself.
    fn evm_before_zero5(db: InMemoryDB) -> ArcEvm {
        evm_with_flags(only_flags(false, false), db)
    }

    fn evm_with_flags(flags: ArcHardforkFlags, db: impl DynDatabase + 'static) -> ArcEvm {
        evm_with(flags, block_env(1), EvmFeatures::empty(), db)
    }

    fn db_with_source_balance(balance: u64) -> InMemoryDB {
        let mut db = genesis_db();
        insert_balance(&mut db, SOURCE, balance);
        db
    }

    /// Sets the balance and warms the account, like a call to it would.
    fn set_warm_balance(evm: &mut ArcEvm, address: Address, balance: U256) {
        let mut account = evm.state_mut().account(&address).unwrap();
        account.warm();
        account.set_balance(balance);
    }

    fn blocklist_in_db(db: &mut InMemoryDB, address: Address) {
        db.insert_account_storage(
            &NATIVE_COIN_CONTROL_ADDRESS,
            &blocklist_storage_slot(address),
            &U256::ONE,
        );
    }

    #[test]
    fn static_call_with_value_is_refused_before_its_memory_operands_are_read() {
        for (value, stop) in [
            (1, InstrStop::CallNotAllowedInsideStatic),
            (0, InstrStop::StackUnderflow),
        ] {
            let mut message = message(SOURCE, TARGET, Bytes::new(), U256::ZERO, PLENTY);
            message.kind = MessageKind::StaticCall;
            let code = vec![op::PUSH1, value, op::PUSH0, op::PUSH0, op::CALL];
            message.code = Bytecode::new_raw(code.into());
            let mut evm = arc_evm_at(PRE_ZERO7, genesis_db());
            assert_eq!(execute(&mut evm, message).stop, stop);
        }
    }

    #[test]
    fn selfdestruct_nonzero_value_has_arc_gas_and_one_transfer_log() {
        for mut evm in [
            evm_before_zero5(db_with_source_balance(42)),
            arc_evm_at(PRE_ZERO7, db_with_source_balance(42)),
        ] {
            let (result, gas_spent) = simulate(&mut evm, SOURCE, TARGET, PLENTY);

            assert_eq!(result.stop, InstrStop::SelfDestruct);
            assert_eq!(gas_spent, 32_600);
            assert_eq!(result.gas.refunded(), 0);
            assert_eq!(balance(&mut evm, SOURCE), U256::ZERO);
            assert_eq!(balance(&mut evm, TARGET), U256::from(42));
            assert_eq!(
                evm.logs(),
                [eip7708_transfer_log(SOURCE, TARGET, U256::from(42))]
            );
        }
    }

    #[test]
    fn selfdestruct_zero_balance_and_warm_target_preserve_mainnet_gas() {
        let mut zero = evm_before_zero5(genesis_db());
        let (zero_result, gas_spent) = simulate(&mut zero, SOURCE, TARGET, PLENTY);
        assert_eq!(zero_result.stop, InstrStop::SelfDestruct);
        assert_eq!(gas_spent, 7_600);
        assert_eq!(zero_result.gas.refunded(), 0);
        assert!(zero.logs().is_empty());

        let mut warm = evm_before_zero5(db_with_source_balance(42));
        set_warm_balance(&mut warm, TARGET, U256::ONE);
        let (warm_result, gas_spent) = simulate(&mut warm, SOURCE, TARGET, PLENTY);
        assert_eq!(warm_result.stop, InstrStop::SelfDestruct);
        assert_eq!(gas_spent, STATIC_GAS_COST);
        assert_eq!(warm_result.gas.refunded(), 0);
    }

    #[test]
    fn selfdestruct_low_gas_cold_target_halts_out_of_gas() {
        let initial_gas = STATIC_GAS_COST + 100;
        let mut evm = evm_before_zero5(db_with_source_balance(1));

        let (result, gas_spent) = simulate(&mut evm, SOURCE, TARGET, initial_gas);

        assert_eq!(result.stop, InstrStop::OutOfGas);
        assert_eq!(gas_spent, initial_gas);
        assert_eq!(balance(&mut evm, SOURCE), U256::ONE);
        assert!(evm.logs().is_empty());
    }

    #[test]
    fn zero8_uses_transaction_warmth_for_selfdestruct_target() {
        let initial_gas = STATIC_GAS_COST + 100;

        for flags in [only_flags(false, false), only_flags(true, false)] {
            let mut evm = evm_with_flags(flags, db_with_source_balance(1));
            set_warm_balance(&mut evm, TARGET, U256::ONE);

            let (result, _) = simulate(&mut evm, SOURCE, TARGET, initial_gas);

            assert_eq!(result.stop, InstrStop::OutOfGas);
            assert_eq!(balance(&mut evm, SOURCE), U256::ONE);
            assert_eq!(balance(&mut evm, TARGET), U256::ONE);
        }

        for flags in [only_flags(false, true), only_flags(true, true)] {
            let mut evm = evm_with_flags(flags, db_with_source_balance(1));
            set_warm_balance(&mut evm, TARGET, U256::ONE);

            let (result, gas_spent) = simulate(&mut evm, SOURCE, TARGET, initial_gas);

            assert_eq!(result.stop, InstrStop::SelfDestruct);
            assert_eq!(gas_spent, STATIC_GAS_COST);
            assert_eq!(balance(&mut evm, SOURCE), U256::ZERO);
            assert_eq!(balance(&mut evm, TARGET), U256::from(2));
        }
    }

    #[test]
    fn zero8_does_not_carry_target_warmth_across_transactions() {
        let initial_gas = STATIC_GAS_COST + 100;
        let mut evm = evm_with_flags(only_flags(false, true), db_with_source_balance(1));
        set_warm_balance(&mut evm, TARGET, U256::ONE);
        evm.state_mut().commit_transaction();

        let (result, _) = simulate(&mut evm, SOURCE, TARGET, initial_gas);

        assert_eq!(result.stop, InstrStop::OutOfGas);
        assert_eq!(balance(&mut evm, SOURCE), U256::ONE);
        assert_eq!(balance(&mut evm, TARGET), U256::ONE);
    }

    #[test]
    fn selfdestruct_rejection_order_is_zero_self_target_then_source() {
        let mut blocked_source = db_with_source_balance(42);
        blocklist_in_db(&mut blocked_source, SOURCE);

        let mut zero = evm_before_zero5(blocked_source.clone());
        let (result, _) = simulate(&mut zero, SOURCE, Address::ZERO, PLENTY);
        assert_eq!(result.stop, InstrStop::Revert);
        assert_eq!(result.output, revert_message(ERR_ZERO_ADDRESS));

        let mut same = evm_before_zero5(blocked_source.clone());
        let (result, _) = simulate(&mut same, SOURCE, SOURCE, PLENTY);
        assert_eq!(result.stop, InstrStop::Revert);
        assert!(result.output.is_empty());

        let mut blocked_both = blocked_source;
        blocklist_in_db(&mut blocked_both, TARGET);
        let mut both = evm_before_zero5(blocked_both);
        // The reads stay warm in the calling contract's transaction, but a reverted frame
        // rolls them back, so look at them from inside: check the accounts directly.
        assert!(matches!(
            check_accounts(&mut both, SOURCE, TARGET, false),
            Ok(Some(SelfdestructRefusal::Reason(ERR_BLOCKED_ADDRESS)))
        ));
        let control = NATIVE_COIN_CONTROL_ADDRESS;
        assert!(is_slot_warm(
            &mut both,
            control,
            blocklist_storage_slot(TARGET)
        ));
        assert!(!is_slot_warm(
            &mut both,
            control,
            blocklist_storage_slot(SOURCE)
        ));
        let (result, _) = simulate(&mut both, SOURCE, TARGET, PLENTY);
        assert_eq!(result.stop, InstrStop::Revert);
        assert_eq!(result.output, revert_message(ERR_BLOCKED_ADDRESS));
    }

    #[test]
    fn selfdestruct_rejects_an_already_destroyed_target() {
        let mut evm = evm_before_zero5(db_with_source_balance(42));
        evm.state_mut().account(&TARGET).unwrap().mark_destructed();

        let (result, _) = simulate(&mut evm, SOURCE, TARGET, PLENTY);

        assert_eq!(result.stop, InstrStop::Revert);
        assert_eq!(
            result.output,
            revert_message(ERR_SELFDESTRUCTED_BALANCE_INCREASED)
        );
        assert_eq!(balance(&mut evm, SOURCE), U256::from(42));
        assert!(evm.logs().is_empty());
    }

    #[test]
    fn selfdestruct_obeys_eip6780_created_local_deletion_boundary() {
        let mut db = genesis_db();
        insert_contract(&mut db, SOURCE, 42, selfdestruct_code(TARGET));

        for flags in [only_flags(false, false), only_flags(true, true)] {
            for created in [false, true] {
                let mut evm = evm_with_flags(flags, db.clone());
                if created {
                    evm.state_mut().account(&SOURCE).unwrap().mark_created();
                }

                let (result, _) = simulate(&mut evm, SOURCE, TARGET, PLENTY);

                assert_eq!(result.stop, InstrStop::SelfDestruct);
                // Destroying the contract does not log a second time.
                assert_eq!(evm.logs().len(), 1);
                let source = evm.state_mut().account(&SOURCE).unwrap();
                assert_eq!(source.is_destructed(), created);
                assert_eq!(source.balance(), U256::ZERO);
                assert!(!source.is_empty_code_hash());
            }
        }
    }

    #[derive(Debug)]
    struct InjectedStorageError;

    impl fmt::Display for InjectedStorageError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("injected native coin control storage error")
        }
    }

    impl Error for InjectedStorageError {}

    /// Fails to read the blocklist status of `TARGET` and `SOURCE`.
    struct FailingBlocklistDb {
        inner: InMemoryDB,
        ncc_reads: Rc<RefCell<Vec<U256>>>,
    }

    impl Database for FailingBlocklistDb {
        type Error = InjectedStorageError;

        fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            Ok(DynDatabase::get_account(&mut self.inner, address).unwrap())
        }

        fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
            Ok(DynDatabase::get_code_by_hash(&mut self.inner, code_hash).unwrap())
        }

        fn get_storage(&mut self, address: &Address, key: &U256) -> Result<U256, Self::Error> {
            if *address == NATIVE_COIN_CONTROL_ADDRESS {
                self.ncc_reads.borrow_mut().push(*key);
                if [TARGET, SOURCE].map(blocklist_storage_slot).contains(key) {
                    return Err(InjectedStorageError);
                }
            }
            Ok(DynDatabase::get_storage(&mut self.inner, address, key).unwrap())
        }

        fn get_block_hash(&mut self, number: &U256) -> Result<B256, Self::Error> {
            Ok(DynDatabase::get_block_hash(&mut self.inner, number).unwrap())
        }
    }

    #[test]
    fn selfdestruct_blocklist_db_error_aborts_the_transaction() {
        let sender = Address::with_last_byte(0x72);
        for flags in [
            only_flags(false, false),
            only_flags(true, false),
            only_flags(false, true),
        ] {
            let mut inner = genesis_db();
            insert_balance(&mut inner, sender, 1_000_000);
            insert_contract(&mut inner, SOURCE, 42, selfdestruct_code(TARGET));
            let ncc_reads = Rc::new(RefCell::new(Vec::new()));
            let db = FailingBlocklistDb {
                inner,
                ncc_reads: ncc_reads.clone(),
            };
            let mut evm = evm_with_flags(flags, Db::new(db));

            let error = evm.transact(&call_tx(sender, SOURCE, 100_000)).unwrap_err();

            assert!(
                matches!(&error, HandlerError::Database(error)
                    if error.to_string().contains("injected native coin control storage error")),
                "{error:?}"
            );
            assert_eq!(
                *ncc_reads.borrow(),
                [sender, TARGET].map(blocklist_storage_slot)
            );
            assert_eq!(evm.state().loaded_accounts().count(), 0);
            assert!(evm.logs().is_empty());
            assert_eq!(balance(&mut evm, SOURCE), U256::from(42));
            assert_eq!(balance(&mut evm, TARGET), U256::ZERO);
        }
    }
}
