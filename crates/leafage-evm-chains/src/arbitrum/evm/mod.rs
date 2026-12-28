mod classic;
mod context;
mod handler;
mod instructions;
mod multigas;
mod poster_gas;
mod retryable;
mod stylus;

use crate::arbitrum::hardforks::ArbitrumHardfork;
use crate::arbitrum::precompile::{ArbitrumContext, ArbitrumPrecompileEnv, ArbitrumPrecompiles};
use crate::arbitrum::tx::ArbitrumTxEnv;
use leafage_evm_types::{BlockEnv, CfgEnv};
use revm::context::{Context, ContextSetters, Evm, FrameStack, JournalTr, LocalContextTr};
use revm::handler::evm::{ContextDbError, FrameInitResult};
use revm::handler::instructions::{EthInstructions, InstructionProvider};
use revm::handler::{
    EthFrame, EvmTr, ExecuteCommitEvm, ExecuteEvm, FrameInitOrResult, FrameResult, Handler,
    ItemOrResult, PrecompileProvider,
};
use revm::inspector::handler::frame_end;
use revm::inspector::{
    inspect_instructions, InspectCommitEvm, InspectEvm, Inspector, InspectorEvmTr, InspectorHandler,
};
use revm::interpreter::interpreter::EthInterpreter;
use revm::interpreter::interpreter_action::FrameInit;
use revm::interpreter::interpreter_types::ReturnData;
use revm::interpreter::{
    CallOutcome, CallScheme, FrameInput, Gas, InstructionResult, InterpreterResult,
};
use revm::state::EvmState;
use revm::{
    context_interface::{
        result::{EVMError, ExecutionResult, HaltReason, ResultAndState},
        Cfg, ContextTr,
    },
    Database, DatabaseCommit, DatabaseRef, Journal,
};
use std::ops::{Deref, DerefMut};

pub use self::context::{ArbitrumCallContext, ArbitrumExecutionContext};
use self::handler::ArbitrumHandler;
pub(crate) use self::multigas::{ArbMultiGas, ArbResourceKind, NUM_RESOURCE_KIND};
pub use self::poster_gas::{ArbPosterCharge, PosterGasTx};
pub(crate) use self::retryable::{
    ArbRetryableState, RetryableError, SubmitRetryableHalt, SubmitRetryableOutcome,
};

pub struct ArbitrumEvm<DB: Database + DatabaseRef, I> {
    pub inner: Evm<
        ArbitrumContext<DB>,
        I,
        EthInstructions<EthInterpreter, ArbitrumContext<DB>>,
        ArbitrumPrecompiles,
        EthFrame,
    >,
}

impl<DB: Database + DatabaseRef, I> ArbitrumEvm<DB, I> {
    pub fn new(
        mut block_env: BlockEnv,
        mut cfg: CfgEnv<ArbitrumHardfork>,
        db: DB,
        inspector: I,
        mut precompile_env: ArbitrumPrecompileEnv,
        mut execution_context: ArbitrumExecutionContext,
    ) -> Self {
        let classic =
            precompile_env.execution_mode == crate::arbitrum::ArbitrumExecutionMode::Classic;
        if classic {
            // Classic's EVM opcode set predates Shanghai. Never activate Nitro
            // features from a numerically similar Classic ArbOS version.
            ArbitrumHardfork::Berlin.apply_cfg(&mut cfg);
            cfg.disable_eip7623 = true;
            execution_context.set_current_l2_context(block_env.number, 0);
            block_env.beneficiary = alloy::primitives::Address::ZERO;
            block_env.difficulty = alloy::primitives::U256::from(2_500_000_000_000_000u64);
            block_env.prevrandao = None;
            block_env.basefee = 0;
            precompile_env.current_arbos_version = 0;
        }
        let hardfork = cfg.spec;
        let spec = hardfork.into();
        execution_context.set_current_arbos_version(precompile_env.current_arbos_version);
        execution_context.set_ape_yield(precompile_env.ape_yield && !classic);
        Self {
            inner: Evm {
                ctx: Context {
                    block: block_env,
                    tx: ArbitrumTxEnv::default(),
                    cfg,
                    journaled_state: Journal::new(db),
                    chain: execution_context,
                    local: Default::default(),
                    error: Ok(()),
                },
                inspector,
                instruction: if classic {
                    classic::instructions()
                } else {
                    instructions::arbitrum_instructions(spec)
                },
                precompiles: ArbitrumPrecompiles::new_with_env(hardfork, precompile_env),
                frame_stack: Default::default(),
            },
        }
    }

    pub const fn ctx(&self) -> &ArbitrumContext<DB> {
        &self.inner.ctx
    }

    pub fn ctx_mut(&mut self) -> &mut ArbitrumContext<DB> {
        &mut self.inner.ctx
    }

    /// Execute one read-only transaction, skipping `reward_beneficiary` and
    /// clearing all journaled and per-transaction execution state afterwards
    /// (both on `Ok` and `Err`) so this EVM instance can be reused across calls.
    /// Returns any retryables scheduled by the transaction so the caller can
    /// replay with full state commitment if needed.
    pub fn transact_read_only(
        &mut self,
        tx: ArbitrumTxEnv,
    ) -> Result<
        (
            ExecutionResult<HaltReason>,
            std::collections::VecDeque<crate::arbitrum::tx::ArbitrumRetryTx>,
        ),
        EVMError<<DB as Database>::Error>,
    > {
        self.inner.ctx.chain.reset_for_next_tx();
        self.inner.ctx.set_tx(tx);
        let res = if self.inner.precompiles.is_classic() {
            classic::ClassicHandler::new().run(self)
        } else {
            ArbitrumHandler::new_without_beneficiary_reward().run(self)
        };
        let scheduled = self.inner.ctx.chain.take_scheduled_retryables();
        let _ = self.inner.ctx.journal_mut().finalize();
        self.inner.ctx.local.clear();
        self.inner.frame_stack.clear();
        self.inner.ctx.error = Ok(());
        res.map(|result| (result, scheduled))
    }

    fn note_frame_context(&mut self, frame_init: &FrameInit) {
        let callers_caller = self.current_frame_caller();
        self.inner
            .ctx
            .chain
            .set_current_call(frame_init.depth.saturating_add(1), callers_caller);
    }

    fn current_frame_caller(&mut self) -> alloy::primitives::Address {
        if self.inner.frame_stack.index().is_none() {
            return alloy::primitives::Address::ZERO;
        }

        match &self.inner.frame_stack.get().input {
            FrameInput::Call(inputs) => inputs.caller,
            FrameInput::Create(inputs) => inputs.caller(),
            FrameInput::Empty => alloy::primitives::Address::ZERO,
        }
    }

    fn counted_frame_address(frame: &EthFrame) -> Option<alloy::primitives::Address> {
        match &frame.input {
            FrameInput::Call(inputs)
                if !matches!(
                    inputs.scheme,
                    CallScheme::DelegateCall | CallScheme::CallCode
                ) =>
            {
                Some(inputs.target_address)
            }
            FrameInput::Create(_) => frame.data.created_address(),
            FrameInput::Call(_) | FrameInput::Empty => None,
        }
    }

    pub(super) fn pop_frame(&mut self) {
        let counted_address = {
            let frame = self.inner.frame_stack.get();
            Self::counted_frame_address(frame)
        };
        self.inner.frame_stack.pop();
        if let Some(address) = counted_address {
            self.inner.ctx.chain.exit_contract_frame(address);
        }
    }
}

impl<DB: Database + DatabaseRef, I> Deref for ArbitrumEvm<DB, I> {
    type Target = ArbitrumContext<DB>;

    fn deref(&self) -> &Self::Target {
        self.ctx()
    }
}

impl<DB: Database + DatabaseRef, I> DerefMut for ArbitrumEvm<DB, I> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.ctx_mut()
    }
}

impl<DB, INSP> EvmTr for ArbitrumEvm<DB, INSP>
where
    DB: Database + DatabaseRef,
{
    type Context = ArbitrumContext<DB>;
    type Instructions = EthInstructions<EthInterpreter, ArbitrumContext<DB>>;
    type Precompiles = ArbitrumPrecompiles;
    type Frame = EthFrame;

    fn all(
        &self,
    ) -> (
        &Self::Context,
        &Self::Instructions,
        &Self::Precompiles,
        &FrameStack<Self::Frame>,
    ) {
        self.inner.all()
    }

    fn all_mut(
        &mut self,
    ) -> (
        &mut Self::Context,
        &mut Self::Instructions,
        &mut Self::Precompiles,
        &mut FrameStack<Self::Frame>,
    ) {
        self.inner.all_mut()
    }

    fn frame_init(
        &mut self,
        frame_init: FrameInit,
    ) -> Result<FrameInitResult<'_, Self::Frame>, ContextDbError<Self::Context>> {
        self.note_frame_context(&frame_init);
        let classic = self.inner.precompiles.is_classic();
        let parent_depth = frame_init.depth;
        let call_address = if let FrameInput::Call(inputs) = &frame_init.frame_input {
            Some(inputs.bytecode_address)
        } else {
            None
        };
        if classic {
            self.inner.ctx.chain.reset_classic_frame(parent_depth + 1);
            if let FrameInput::Call(inputs) = &frame_init.frame_input {
                if classic::reserved_delegate_call(inputs) {
                    self.inner
                        .ctx
                        .chain
                        .classic_frame_mut(parent_depth)
                        .preserve_return_data = true;
                    return Ok(ItemOrResult::Result(FrameResult::Call(CallOutcome::new(
                        InterpreterResult {
                            result: InstructionResult::Revert,
                            output: Default::default(),
                            gas: Gas::new(inputs.gas_limit),
                        },
                        inputs.return_memory_offset.clone(),
                    ))));
                }
                if matches!(inputs.scheme, CallScheme::CallCode) && !inputs.call_value().is_zero() {
                    return Err(revm::context_interface::context::ContextError::Custom(
                        "Arbitrum Classic: nonzero-value CALLCODE requires Classic account transfer handling".into()
                    ));
                }
            }
        }
        let is_first_init = self.inner.frame_stack.index().is_none();
        let new_frame = if is_first_init {
            self.inner.frame_stack.start_init()
        } else {
            self.inner.frame_stack.get_next()
        };
        let result = EthFrame::init_with_context(
            new_frame,
            &mut self.inner.ctx,
            &mut self.inner.precompiles,
            frame_init,
        )?;

        if classic && parent_depth != 0 {
            if let ItemOrResult::Result(FrameResult::Call(outcome)) = &result {
                if *outcome.instruction_result() == InstructionResult::OutOfFunds {
                    if let Some(address) = call_address {
                        let account = self
                            .inner
                            .ctx
                            .journal_mut()
                            .load_account_with_code(address)?;
                        let has_code = account
                            .info
                            .code
                            .as_ref()
                            .is_some_and(|code| !code.is_empty());
                        let builtin = PrecompileProvider::<ArbitrumContext<DB>>::contains(
                            &self.inner.precompiles,
                            &address,
                        );
                        if !has_code && !builtin {
                            // Classic keeps returnInfo for empty-runtime contracts,
                            // but clears it for EOAs. Account StateDiffs cannot
                            // identify the private contractInfo distinction.
                            return Err(revm::context_interface::context::ContextError::Custom(
                                "Arbitrum Classic: insufficient-balance CALL to an empty-code account requires Classic account metadata".into()
                            ));
                        }
                        self.inner
                            .ctx
                            .chain
                            .classic_frame_mut(parent_depth)
                            .preserve_return_data = true;
                    }
                }
            }
        }
        let ItemOrResult::Item(token) = result else {
            let ItemOrResult::Result(result) = result else {
                unreachable!()
            };
            return Ok(ItemOrResult::Result(result));
        };
        if is_first_init {
            // SAFETY: `token` was produced by `start_init` on this stack.
            unsafe { self.inner.frame_stack.end_init(token) };
        } else {
            // SAFETY: `token` was produced by `get_next` on this initialized stack.
            unsafe { self.inner.frame_stack.push(token) };
        }
        let counted_address = {
            let frame = self.inner.frame_stack.get();
            Self::counted_frame_address(frame)
        };
        if let Some(address) = counted_address {
            self.inner.ctx.chain.enter_contract_frame(address);
        }
        // ApeChain: nitro `evm.create` disables yield right after the value
        // transfer, inside the frame's checkpoint.
        if self.inner.ctx.chain.ape_yield() {
            let frame = self.inner.frame_stack.get();
            if let (FrameInput::Create(_), Some(created)) =
                (&frame.input, frame.data.created_address())
            {
                crate::arbitrum::precompile::ape_on_create(&mut self.inner.ctx, created)
                    .map_err(revm::context_interface::context::ContextError::Db)?;
            }
        }
        Ok(ItemOrResult::Item(self.inner.frame_stack.get()))
    }

    fn frame_run(
        &mut self,
    ) -> Result<FrameInitOrResult<Self::Frame>, ContextDbError<Self::Context>> {
        if let Some(arbos_version) = stylus::frame_stylus_version(self)? {
            return stylus::run_stylus_frame::<stylus::Plain, _, _>(self, arbos_version);
        }

        let frame = self.inner.frame_stack.get();
        let context = &mut self.inner.ctx;
        let instructions = &mut self.inner.instruction;
        let action = frame.interpreter.run_plain(
            instructions.instruction_table(),
            instructions.gas_table(),
            context,
        );
        stylus::process_next_action(context, frame, action).inspect(|item| {
            if item.is_result() {
                frame.set_finished(true);
            }
        })
    }

    fn frame_return_result(
        &mut self,
        result: FrameResult,
    ) -> Result<Option<FrameResult>, ContextDbError<Self::Context>> {
        if self.inner.ctx.chain.multi_gas_arbos_version().is_some() {
            if let FrameResult::Create(outcome) = &result {
                if outcome.instruction_result().is_ok() {
                    let code_deposit_gas = self
                        .inner
                        .ctx
                        .cfg()
                        .gas_params()
                        .code_deposit_cost(outcome.output().len());
                    self.inner
                        .ctx
                        .chain_mut()
                        .record_multi_gas(ArbResourceKind::StorageGrowth, code_deposit_gas);
                }
            }
        }
        if self.inner.frame_stack.get().is_finished() {
            self.pop_frame();
        }
        if self.inner.frame_stack.index().is_none() {
            return Ok(Some(result));
        }
        let mut old_return_data = None;
        if self.inner.precompiles.is_classic() {
            let depth = self.inner.ctx.journal().depth();
            if let FrameResult::Call(outcome) = &result {
                let frame = self.inner.ctx.chain.classic_frame_mut(depth);
                if std::mem::take(&mut frame.preserve_return_data) {
                    old_return_data = Some(
                        self.inner
                            .frame_stack
                            .get()
                            .interpreter
                            .return_data
                            .buffer()
                            .clone(),
                    );
                } else {
                    frame.has_return_data = true;
                    if outcome.instruction_result().is_ok_or_revert() {
                        self.inner.ctx.chain.classic_memory_write(
                            depth,
                            outcome.memory_start(),
                            outcome.memory_length().min(outcome.output().len()),
                        );
                    }
                }
            }
        }
        self.inner
            .frame_stack
            .get()
            .return_result::<_, ContextDbError<Self::Context>>(&mut self.inner.ctx, result)?;
        if let Some(data) = old_return_data {
            self.inner
                .frame_stack
                .get()
                .interpreter
                .return_data
                .set_buffer(data);
        }
        Ok(None)
    }
}

impl<DB, INSP> ExecuteEvm for ArbitrumEvm<DB, INSP>
where
    DB: Database + DatabaseRef,
{
    type ExecutionResult = ExecutionResult<HaltReason>;
    type State = EvmState;
    type Error = EVMError<<DB as Database>::Error>;
    type Tx = ArbitrumTxEnv;
    type Block = BlockEnv;

    fn set_block(&mut self, block: Self::Block) {
        self.inner.ctx.set_block(block);
    }

    fn transact_one(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        if self.inner.precompiles.is_classic() {
            classic::ClassicHandler::new().run(self)
        } else {
            ArbitrumHandler::new().run(self)
        }
    }

    fn finalize(&mut self) -> Self::State {
        self.inner.ctx.journal_mut().finalize()
    }

    fn replay(&mut self) -> Result<ResultAndState, Self::Error> {
        let result = if self.inner.precompiles.is_classic() {
            classic::ClassicHandler::new().run(self)
        } else {
            ArbitrumHandler::new().run(self)
        };
        result.map(|result| {
            let state = self.finalize();
            ResultAndState::new(result, state)
        })
    }
}

impl<DB, INSP> ExecuteCommitEvm for ArbitrumEvm<DB, INSP>
where
    DB: Database + DatabaseCommit + DatabaseRef,
{
    fn commit(&mut self, state: Self::State) {
        self.inner.ctx.db_mut().commit(state);
    }
}

impl<DB, INSP> InspectEvm for ArbitrumEvm<DB, INSP>
where
    DB: Database + DatabaseRef,
    INSP: Inspector<ArbitrumContext<DB>, EthInterpreter>,
{
    type Inspector = INSP;

    fn set_inspector(&mut self, inspector: Self::Inspector) {
        self.inner.inspector = inspector;
    }

    fn inspect_one_tx(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        if self.inner.precompiles.is_classic() {
            classic::ClassicHandler::new().inspect_run(self)
        } else {
            ArbitrumHandler::new().inspect_run(self)
        }
    }
}

impl<DB, INSP> InspectCommitEvm for ArbitrumEvm<DB, INSP>
where
    DB: Database + DatabaseCommit + DatabaseRef,
    INSP: Inspector<ArbitrumContext<DB>, EthInterpreter>,
{
}

impl<DB, INSP> InspectorEvmTr for ArbitrumEvm<DB, INSP>
where
    DB: Database + DatabaseRef,
    INSP: Inspector<ArbitrumContext<DB>, EthInterpreter>,
{
    type Inspector = INSP;

    fn all_inspector(
        &self,
    ) -> (
        &Self::Context,
        &Self::Instructions,
        &Self::Precompiles,
        &FrameStack<Self::Frame>,
        &Self::Inspector,
    ) {
        self.inner.all_inspector()
    }

    fn all_mut_inspector(
        &mut self,
    ) -> (
        &mut Self::Context,
        &mut Self::Instructions,
        &mut Self::Precompiles,
        &mut FrameStack<Self::Frame>,
        &mut Self::Inspector,
    ) {
        self.inner.all_mut_inspector()
    }

    fn inspect_frame_run(
        &mut self,
    ) -> Result<FrameInitOrResult<Self::Frame>, ContextDbError<Self::Context>> {
        let Some(arbos_version) = stylus::frame_stylus_version(self)? else {
            let (ctx, inspector, frame, instructions) =
                self.inner.ctx_inspector_frame_instructions();
            let action = inspect_instructions(
                ctx,
                &mut frame.interpreter,
                inspector,
                instructions.instruction_table(),
                instructions.gas_table(),
            );
            let mut result = stylus::process_next_action(ctx, frame, action);
            if let Ok(ItemOrResult::Result(frame_result)) = &mut result {
                let (ctx, inspector, frame) = self.inner.ctx_inspector_frame();
                let input = frame.input.clone();
                frame_end(ctx, inspector, &input, frame_result);
                frame.set_finished(true);
            }
            return result;
        };
        // Traced path: run the Stylus body, not the EVM opcode loop (which would
        // halt on the 0xEF prefix — the same class as PR #184 B2). Fire the
        // inspector's call_end so the trace records the frame exit; the `call`
        // hook already fired in inspect_frame_init, so skipping the end would
        // corrupt the inspector's call stack.
        let mut result = stylus::run_stylus_frame::<stylus::Traced, _, _>(self, arbos_version);
        if let Ok(ItemOrResult::Result(frame_result)) = &mut result {
            let (ctx, inspector, frame) = self.inner.ctx_inspector_frame();
            let input = frame.input.clone();
            frame_end(ctx, inspector, &input, frame_result);
        }
        result
    }
}

#[cfg(test)]
mod ape_model_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arbitrum::arbos_state;
    use revm::bytecode::Bytecode;
    use revm::context::TxEnv;
    use revm::database::{in_memory_db::CacheDB, EmptyDB};
    use revm::inspector::NoOpInspector;
    use revm::primitives::{Address, Bytes, TxKind, U256};
    use revm::state::AccountInfo;

    type TestDb = CacheDB<EmptyDB>;

    fn test_db(arbos_version: u64) -> TestDb {
        let caller = Address::with_last_byte(1);
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(1_000_000_000_000_000_000u128),
                ..Default::default()
            },
        );
        db.insert_account_storage(
            arbos_state::ARBOS_STATE_ADDRESS,
            arbos_state::slot_at(&[], arbos_state::ARBOS_VERSION_OFFSET),
            U256::from(arbos_version),
        )
        .expect("seed ArbOS version");
        db
    }

    fn test_evm<I>(arbos_version: u64, inspector: I) -> ArbitrumEvm<TestDb, I> {
        ArbitrumEvm::new(
            BlockEnv {
                gas_limit: 1_000_000,
                ..Default::default()
            },
            CfgEnv::new_with_spec(ArbitrumHardfork::Prague),
            test_db(arbos_version),
            inspector,
            ArbitrumPrecompileEnv {
                current_arbos_version: arbos_version,
                ..Default::default()
            },
            ArbitrumExecutionContext::default(),
        )
    }

    fn initcode_returning(runtime: &[u8]) -> Bytes {
        assert!(runtime.len() <= u8::MAX as usize);
        let len = runtime.len() as u8;
        let mut initcode = vec![
            0x60, len, // PUSH1 runtime length
            0x60, 0x0c, // PUSH1 runtime offset
            0x60, 0x00, // PUSH1 memory offset
            0x39, // CODECOPY
            0x60, len, // PUSH1 runtime length
            0x60, 0x00, // PUSH1 memory offset
            0xf3, // RETURN
        ];
        initcode.extend_from_slice(runtime);
        Bytes::from(initcode)
    }

    fn create_tx(runtime: &[u8]) -> ArbitrumTxEnv {
        ArbitrumTxEnv::new(
            TxEnv {
                caller: Address::with_last_byte(1),
                gas_limit: 1_000_000,
                kind: TxKind::Create,
                data: initcode_returning(runtime),
                ..Default::default()
            },
            Default::default(),
        )
    }

    fn ape_evm(ape_yield: bool) -> ArbitrumEvm<TestDb, ()> {
        let mut db = test_db(59);
        db.insert_account_storage(
            arbos_state::ARBOS_STATE_ADDRESS,
            arbos_state::slot_at(&[], leafage_evm_types::ape_yield::APE_SHARE_PRICE_OFFSET),
            U256::from(1_000_000_007u64),
        )
        .expect("seed share price");
        ArbitrumEvm::new(
            BlockEnv {
                gas_limit: 1_000_000,
                ..Default::default()
            },
            CfgEnv::new_with_spec(ArbitrumHardfork::Prague),
            db,
            (),
            ArbitrumPrecompileEnv {
                current_arbos_version: 59,
                ape_yield,
                ..Default::default()
            },
            ArbitrumExecutionContext::default(),
        )
    }

    fn ape_create_tx(value: u64, initcode: Bytes) -> ArbitrumTxEnv {
        ArbitrumTxEnv::new(
            TxEnv {
                caller: Address::with_last_byte(1),
                gas_limit: 1_000_000,
                kind: TxKind::Create,
                value: U256::from(value),
                data: initcode,
                ..Default::default()
            },
            Default::default(),
        )
    }

    fn ape_slots(state: &EvmState, account: Address) -> Option<[U256; 4]> {
        use leafage_evm_types::ape_yield::{ape_yield_slot, APE_YIELD_ADDRESS};
        let hash = revm::primitives::keccak256(account);
        let yield_account = state.get(&APE_YIELD_ADDRESS)?;
        Some(std::array::from_fn(|i| {
            yield_account
                .storage
                .get(&ape_yield_slot(hash, i))
                .map(|slot| slot.present_value())
                .unwrap_or_default()
        }))
    }

    #[test]
    fn ape_create_with_value_disables_yield() {
        use revm::ExecuteEvm;
        let mut evm = ape_evm(true);
        let ResultAndState { result, state } = evm
            .transact(ape_create_tx(1_000, initcode_returning(&[0x00])))
            .expect("execute CREATE");
        assert!(result.is_success(), "{result:?}");
        let created = Address::with_last_byte(1).create(0);
        assert_eq!(
            ape_slots(&state, created),
            Some([
                U256::from(1u8) << 248,
                U256::from(1_000),
                U256::ZERO,
                U256::ZERO
            ])
        );
    }

    #[test]
    fn ape_create_then_selfdestruct_leaves_no_yield_fields() {
        use revm::ExecuteEvm;
        let beneficiary = Address::with_last_byte(0xbe);
        let mut initcode = vec![0x73]; // PUSH20 beneficiary
        initcode.extend_from_slice(beneficiary.as_slice());
        initcode.push(0xff); // SELFDESTRUCT
        let mut evm = ape_evm(true);
        let ResultAndState { result, state } = evm
            .transact(ape_create_tx(1_000, Bytes::from(initcode)))
            .expect("execute CREATE");
        assert!(result.is_success(), "{result:?}");
        let created = Address::with_last_byte(1).create(0);
        assert_eq!(ape_slots(&state, created), Some([U256::ZERO; 4]));
        assert_eq!(state[&beneficiary].info.balance, U256::from(1_000));
    }

    #[test]
    fn create_without_ape_yield_writes_no_yield_fields() {
        use revm::ExecuteEvm;
        let mut evm = ape_evm(false);
        let ResultAndState { result, state } = evm
            .transact(ape_create_tx(1_000, initcode_returning(&[0x00])))
            .expect("execute CREATE");
        assert!(result.is_success(), "{result:?}");
        assert_eq!(
            ape_slots(&state, Address::with_last_byte(1).create(0)),
            None
        );
    }

    #[test]
    fn create_eip3541_exception_uses_arbos_component_matrix() {
        let classic = [0xef, 0xf0, 0x00, 0x01];
        let fragment = [0xef, 0xf0, 0x01, 0x01];
        let root = [0xef, 0xf0, 0x02, 0x01];
        let invalid = [0xef, 0x00, 0x01];
        let cases: &[(u64, &[u8], bool)] = &[
            (29, &classic, false),
            (30, &classic, true),
            (59, &classic, true),
            (59, &root, false),
            (60, &root, true),
            (60, &fragment, true),
            (60, &invalid, false),
        ];

        for &(arbos_version, runtime, accepted) in cases {
            let mut evm = test_evm(arbos_version, ());
            let result = evm
                .transact_one(create_tx(runtime))
                .expect("execute CREATE transaction");
            assert_eq!(
                result.is_success(),
                accepted,
                "ArbOS {arbos_version}, runtime {runtime:02x?}: {result:?}"
            );
        }
    }

    #[test]
    fn traced_create_uses_the_same_stylus_exception() {
        let fragment = [0xef, 0xf0, 0x01, 0x01];
        let invalid = [0xef, 0x00, 0x01];

        let mut accepted = test_evm(60, NoOpInspector);
        assert!(accepted
            .inspect_one_tx(create_tx(&fragment))
            .expect("inspect valid component CREATE")
            .is_success());

        let mut rejected = test_evm(60, NoOpInspector);
        assert!(!rejected
            .inspect_one_tx(create_tx(&invalid))
            .expect("inspect invalid EF CREATE")
            .is_success());
    }

    #[test]
    fn create_restores_the_callers_eip3541_setting() {
        let invalid = [0xef, 0x00, 0x01];
        let mut evm = test_evm(60, ());
        evm.inner.ctx.cfg.disable_eip3541 = true;

        let result = evm
            .transact_one(create_tx(&invalid))
            .expect("execute invalid EF CREATE");

        assert!(!result.is_success(), "invalid EF must still be rejected");
        assert!(evm.inner.ctx.cfg.disable_eip3541);
    }

    #[test]
    fn fragment_component_is_never_executed_directly() {
        let target = Address::from([0x22; 20]);
        let fragment = Bytes::from_static(&[0xef, 0xf0, 0x01, 0x01]);
        let mut evm = test_evm(60, ());
        evm.inner.ctx.db_mut().insert_account_info(
            target,
            AccountInfo::default().with_code(Bytecode::new_raw(fragment)),
        );
        let tx = ArbitrumTxEnv::new(
            TxEnv {
                caller: Address::with_last_byte(1),
                gas_limit: 1_000_000,
                kind: TxKind::Call(target),
                ..Default::default()
            },
            Default::default(),
        );

        let result = evm.transact_one(tx).expect("call fragment component");

        assert!(
            result.is_halt(),
            "fragment must stay on the EVM path and hit invalid 0xEF: {result:?}"
        );
    }
}
