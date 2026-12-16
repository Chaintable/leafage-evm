use super::{ArcContext, ArcEvm};
use crate::arc::handler::ArcHandler;
use alloy::primitives::{Address, Bytes};
use alloy_evm::Database;
use leafage_evm_types::BlockEnv;
use revm::{
    context::{
        result::{EVMError, ExecutionResult, ResultAndState},
        ContextSetters, ContextTr, LocalContextTr, TxEnv,
    },
    handler::Handler,
    inspector::{InspectCommitEvm, InspectEvm, Inspector, InspectorHandler},
    state::EvmState,
    DatabaseCommit, ExecuteCommitEvm, ExecuteEvm, SystemCallEvm,
};

impl<DB: Database, I> ExecuteEvm for ArcEvm<DB, I> {
    type ExecutionResult = ExecutionResult;
    type State = EvmState;
    type Error = EVMError<DB::Error>;
    type Tx = TxEnv;
    type Block = BlockEnv;

    fn set_block(&mut self, block: Self::Block) {
        self.inner.set_block(block);
        self.refresh_execution_spec();
    }

    fn transact_one(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        let result = ArcHandler::new(self.execution_spec().arc_flags).run(self);
        debug_assert!(
            result.is_err() || self.subcall_continuations.is_empty(),
            "stale subcall continuations after transaction"
        );
        self.subcall_continuations.clear();
        result
    }

    fn finalize(&mut self) -> Self::State {
        self.inner.finalize()
    }

    fn replay(&mut self) -> Result<ResultAndState, Self::Error> {
        let result = ArcHandler::new(self.execution_spec().arc_flags).run(self);
        debug_assert!(
            result.is_err() || self.subcall_continuations.is_empty(),
            "stale subcall continuations after replay"
        );
        self.subcall_continuations.clear();
        result.map(|result| ResultAndState::new(result, self.finalize()))
    }
}

impl<DB: Database, I> ArcEvm<DB, I> {
    pub fn transact_read_only(&mut self, tx: TxEnv) -> Result<ExecutionResult, EVMError<DB::Error>> {
        let res = self.transact_one(tx);
        let _ = self.finalize();
        self.inner.ctx.local.clear();
        self.inner.frame_stack.clear();
        self.inner.ctx.error = Ok(());
        res
    }
}

impl<DB, I> ExecuteCommitEvm for ArcEvm<DB, I>
where
    DB: Database + DatabaseCommit,
{
    fn commit(&mut self, state: Self::State) {
        self.inner.ctx.db_mut().commit(state);
    }
}

impl<DB, I> InspectEvm for ArcEvm<DB, I>
where
    DB: Database,
    I: Inspector<ArcContext<DB>>,
{
    type Inspector = I;

    fn set_inspector(&mut self, inspector: Self::Inspector) {
        self.inner.set_inspector(inspector);
    }

    fn inspect_one_tx(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        let result = ArcHandler::new(self.execution_spec().arc_flags).inspect_run(self);
        debug_assert!(
            result.is_err() || self.subcall_continuations.is_empty(),
            "stale subcall continuations after inspected transaction"
        );
        self.subcall_continuations.clear();
        result
    }
}

impl<DB, I> InspectCommitEvm for ArcEvm<DB, I>
where
    DB: Database + DatabaseCommit,
    I: Inspector<ArcContext<DB>>,
{
}

impl<DB: Database, I> SystemCallEvm for ArcEvm<DB, I> {
    fn system_call_one_with_caller(
        &mut self,
        caller: Address,
        system_contract_address: Address,
        data: Bytes,
    ) -> Result<Self::ExecutionResult, Self::Error> {
        // Arc's current system calls are zero-value calls and intentionally use
        // REVM's system-call handler rather than Arc frame-init transfer hooks.
        self.inner
            .system_call_one_with_caller(caller, system_contract_address, data)
    }
}
