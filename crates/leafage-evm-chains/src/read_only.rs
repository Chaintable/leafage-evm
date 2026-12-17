//! Read-only transaction execution helper for EVMs that use `revm`'s default
//! [`Handler`] post-execution flow.
//!
//! Skipping `reward_beneficiary` when the post-transaction state diff is
//! immediately discarded (`eth_call`, `contractMultiCall`, `eth_multiCall`,
//! `eth_estimateGas`) avoids an unnecessary database read of `block.beneficiary`
//! per call without changing return data, revert status, logs, or gas used.

use revm::{
    ExecuteEvm,
    context::ContextSetters,
    context_interface::{
        ContextTr, JournalTr, LocalContextTr,
        result::{ExecutionResult, HaltReasonTr},
    },
    handler::{EthFrame, EvmTr, EvmTrError, FrameResult, Handler},
    interpreter::interpreter::EthInterpreter,
    state::EvmState,
};

struct ReadOnlyMainnetHandler<EVM, ERROR, HALT> {
    _phantom: core::marker::PhantomData<(EVM, ERROR, HALT)>,
}

impl<EVM, ERROR, HALT> Handler for ReadOnlyMainnetHandler<EVM, ERROR, HALT>
where
    EVM: EvmTr<
            Context: ContextTr<Journal: JournalTr<State = EvmState>>,
            Frame = EthFrame<EthInterpreter>,
        >,
    ERROR: EvmTrError<EVM>,
    HALT: HaltReasonTr,
{
    type Evm = EVM;
    type Error = ERROR;
    type HaltReason = HALT;

    #[inline]
    fn reward_beneficiary(
        &self,
        _evm: &mut Self::Evm,
        _exec_result: &mut FrameResult,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Execute `tx` on `evm` using `revm`'s default mainnet handler pipeline with
/// `reward_beneficiary` skipped, clearing the journal and frame/local state
/// afterwards (both on `Ok` and `Err`) so `evm` can be reused across calls.
pub fn transact_main_read_only<EVM, HALT>(
    evm: &mut EVM,
    tx: <EVM::Context as ContextTr>::Tx,
) -> Result<ExecutionResult<HALT>, EVM::Error>
where
    EVM: ExecuteEvm<
            Tx = <EVM::Context as ContextTr>::Tx,
            ExecutionResult = ExecutionResult<HALT>,
        > + EvmTr<
            Context: ContextTr<Journal: JournalTr<State = EvmState>> + ContextSetters,
            Frame = EthFrame<EthInterpreter>,
        >,
    EVM::Error: EvmTrError<EVM>,
    HALT: HaltReasonTr,
{
    evm.all_mut().0.set_tx(tx);
    let mut handler = ReadOnlyMainnetHandler::<EVM, EVM::Error, HALT> {
        _phantom: core::marker::PhantomData,
    };
    let res = handler.run(evm);
    let _ = evm.finalize();
    let (ctx, _, _, frame_stack) = evm.all_mut();
    ctx.local_mut().clear();
    frame_stack.clear();
    *ctx.error() = Ok(());
    res
}
