use crate::rsk::api::{RskContext, RskEvm};
use crate::rsk::handler::RskHandler;
use alloy_evm::Database;
use revm::context::{ContextSetters, TxEnv};
use revm::handler::Handler;
use revm::inspector::InspectorHandler;
use revm::{
    context::BlockEnv,
    context_interface::{
        result::{EVMError, ExecutionResult, ResultAndState},
        ContextTr, LocalContextTr,
    },
    inspector::{InspectCommitEvm, InspectEvm, Inspector},
    state::EvmState,
    DatabaseCommit, ExecuteCommitEvm, ExecuteEvm,
};

impl<DB, INSP> ExecuteEvm for RskEvm<DB, INSP>
where
    DB: Database,
{
    type ExecutionResult = ExecutionResult;
    type State = EvmState;
    type Error = EVMError<DB::Error>;
    type Tx = TxEnv;
    type Block = BlockEnv;

    fn set_block(&mut self, block: Self::Block) {
        self.inner.set_block(block);
    }

    fn transact_one(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        RskHandler::default().run(self)
    }

    fn finalize(&mut self) -> Self::State {
        self.inner.finalize()
    }

    fn replay(&mut self) -> Result<ResultAndState, Self::Error> {
        RskHandler::default().run(self).map(|result| {
            let state = self.finalize();
            ResultAndState::new(result, state)
        })
    }
}

impl<DB, INSP> RskEvm<DB, INSP>
where
    DB: Database,
{
    pub fn transact_read_only(&mut self, tx: TxEnv) -> Result<ExecutionResult, EVMError<DB::Error>> {
        self.inner.ctx.set_tx(tx);
        let res = RskHandler::new_without_beneficiary_reward().run(self);
        let _ = self.finalize();
        self.inner.ctx.local.clear();
        self.inner.frame_stack.clear();
        self.inner.ctx.error = Ok(());
        res
    }
}

impl<DB, INSP> ExecuteCommitEvm for RskEvm<DB, INSP>
where
    DB: Database + DatabaseCommit,
{
    fn commit(&mut self, state: Self::State) {
        self.inner.ctx.db_mut().commit(state);
    }
}

impl<DB, INSP> InspectEvm for RskEvm<DB, INSP>
where
    DB: Database,
    INSP: Inspector<RskContext<DB>>,
{
    type Inspector = INSP;

    fn set_inspector(&mut self, inspector: Self::Inspector) {
        self.inner.set_inspector(inspector);
    }

    fn inspect_one_tx(&mut self, tx: Self::Tx) -> Result<Self::ExecutionResult, Self::Error> {
        self.inner.ctx.set_tx(tx);
        RskHandler::default().inspect_run(self)
    }
}

impl<DB, INSP> InspectCommitEvm for RskEvm<DB, INSP>
where
    DB: Database + DatabaseCommit,
    INSP: Inspector<RskContext<DB>>,
{
}
