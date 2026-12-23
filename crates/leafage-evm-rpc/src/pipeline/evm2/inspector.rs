//! [`TracingInspector`] plus which frames ran an SSTORE.
//!
//! Before Homestead, a contract creation without the gas to deposit its code
//! succeeds with empty code; evm2 drops the code its constructor returned.
//! geth keeps it as the frame's output and fails the transaction
//! (`ErrCodeStoreOutOfGas`), so the code is taken from the constructor's
//! RETURN once it has run, after its memory expansion was paid for.
//!
//! The tracer records no steps, so it needs no step hooks. This one asks evm2
//! for the steps of SSTORE only, and of RETURN before Homestead.
//!
//! Unlike revm, evm2 reports every selfdestruct, so none is filled in here.

use alloy::primitives::{Address, Bytes, Log, U256};
use evm2::interpreter::{opcode::op, InstrStop, Interpreter, Message, MessageResult};
use evm2::{EvmFeatures, EvmTypes, Inspector, InspectorConfig, OpcodeSet};
use evm2_inspectors::tracing::{CallTraceArena, TracingInspector, TracingInspectorConfig};

#[derive(Debug)]
pub(crate) struct PipelineInspector {
    tracer: TracingInspector,
    /// Arena index of every open call frame, innermost last.
    frames: Vec<usize>,
    /// Whether the frame with this arena index ran an SSTORE. Recording
    /// the tracer's steps for that costs a step entry per instruction.
    sstore: Vec<bool>,
    /// For the open frame with the same position: `Some` for a creation,
    /// holding the code its constructor returned once it returns.
    returned: Vec<Option<Bytes>>,
    /// Before Homestead, where a creation may keep no code.
    frontier: bool,
    /// The transaction's own creation could not deposit its code.
    code_deposit_failed: bool,
}

impl PipelineInspector {
    pub(crate) fn new() -> Self {
        let config = TracingInspectorConfig::default_parity()
            .set_steps(false)
            .set_record_logs(true);
        Self {
            tracer: TracingInspector::new(config),
            frames: Vec::new(),
            sstore: Vec::new(),
            returned: Vec::new(),
            frontier: false,
            code_deposit_failed: false,
        }
    }

    /// Whether the transaction creates a contract that could not pay for its
    /// code (before Homestead): geth counts it as failed.
    pub(crate) fn code_deposit_failed(&self) -> bool {
        self.code_deposit_failed
    }

    /// The call traces, and whether each of their nodes ran an SSTORE.
    pub(crate) fn into_traces(self) -> (CallTraceArena, Vec<bool>) {
        (self.tracer.into_traces(), self.sstore)
    }

    fn open_frame(&mut self, depth: u16, nodes_before: usize, create: bool) {
        // The root frame overwrites node 0; nested frames are appended.
        let idx = if depth == 0 { 0 } else { nodes_before };
        self.frames.push(idx);
        self.returned.push(create.then(Bytes::new));
    }

    fn close_frame(&mut self) {
        self.returned.pop();
        self.frames.pop();
    }
}

impl PipelineInspector {
    fn mark_sstore(&mut self) {
        if let Some(&idx) = self.frames.last() {
            if self.sstore.len() <= idx {
                self.sstore.resize(idx + 1, false);
            }
            self.sstore[idx] = true;
        }
    }

    /// The code a constructor returned, once its RETURN has run: before
    /// that, the stack's length is not paid for and may be huge.
    #[cold]
    fn record_return<T: EvmTypes>(&mut self, interp: &Interpreter<'_, '_, T>) {
        let Some(Some(returned)) = self.returned.last_mut() else {
            return;
        };
        if interp.result() == Err(InstrStop::Return) {
            *returned = Bytes::copy_from_slice(interp.output());
        }
    }

    /// A creation that succeeded with no code although its constructor
    /// returned some: it could not pay for the code.
    fn check_code_deposit<T: EvmTypes>(&mut self, result: &MessageResult<T>) {
        let Some(Some(returned)) = self.returned.last() else {
            return;
        };
        if returned.is_empty() || !result.is_success() || !result.output.is_empty() {
            return;
        }
        let returned = returned.clone();
        let Some(&idx) = self.frames.last() else {
            return;
        };
        if idx == 0 && self.frames.len() == 1 {
            self.code_deposit_failed = true;
        }
        if let Some(node) = self.tracer.traces_mut().nodes_mut().get_mut(idx) {
            node.trace.output = returned;
        }
    }
}

impl<T: EvmTypes> Inspector<T> for PipelineInspector {
    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        self.tracer.initialize_interp(interp);
    }

    fn inspector_config(&self) -> InspectorConfig {
        let mut steps = OpcodeSet::EMPTY;
        steps.insert(op::SSTORE);
        if self.frontier {
            steps.insert(op::RETURN);
        }
        InspectorConfig::new().with_steps(steps)
    }

    #[inline(always)]
    fn step(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if interp.opcode() == op::SSTORE {
            self.mark_sstore();
        }
    }

    #[inline(always)]
    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, T>) {
        if self.frontier {
            self.record_return(interp);
        }
    }

    fn log(&mut self, log: &Log, host: &mut T::Host<'_>) {
        Inspector::<T>::log(&mut self.tracer, log, host);
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.frontier = !interp.version().feature(EvmFeatures::EIP2);
        let nodes_before = self.tracer.traces().nodes().len();
        let outcome = self.tracer.call(interp, message);
        if outcome.is_none() {
            self.open_frame(message.depth, nodes_before, false);
        }
        outcome
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.tracer.call_end(interp, message, result);
        self.close_frame();
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &mut Message<T>,
    ) -> Option<MessageResult<T>> {
        self.frontier = !interp.version().feature(EvmFeatures::EIP2);
        let nodes_before = self.tracer.traces().nodes().len();
        let outcome = self.tracer.create(interp, message);
        if outcome.is_none() {
            self.open_frame(message.depth, nodes_before, true);
        }
        outcome
    }

    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, T>,
        message: &Message<T>,
        result: &mut MessageResult<T>,
    ) {
        self.tracer.create_end(interp, message, result);
        self.check_code_deposit::<T>(result);
        self.close_frame();
    }

    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut T::Host<'_>,
    ) {
        Inspector::<T>::selfdestruct(&mut self.tracer, contract, target, value, host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::consensus::{transaction::Recovered, TxLegacy};
    use alloy::primitives::TxKind;
    use evm2::env::BlockEnvExt;
    use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
    use evm2::evm::InMemoryDB;
    use evm2::{AccountInfo, BaseEvmTypes, Evm, Precompiles, SpecId};

    /// PUSH1 100, PUSH1 0, RETURN: 100 zero bytes of code.
    const RETURN_100: &[u8] = &[0x60, 0x64, 0x60, 0x00, 0xf3];

    /// Run a transaction of `gas_limit` to `to` with `input` on `db`.
    fn run(
        spec: SpecId,
        db: InMemoryDB,
        to: TxKind,
        input: &'static [u8],
        gas_limit: u64,
    ) -> (bool, PipelineInspector) {
        let block = BlockEnvExt {
            gas_limit: U256::from(30_000_000),
            ..Default::default()
        };
        let mut evm = Evm::<BaseEvmTypes>::new(
            spec,
            block,
            ethereum_tx_registry(spec),
            db,
            Precompiles::base(spec),
        );
        let tx = TxEnvelope::Legacy(TxLegacy {
            gas_limit,
            to,
            input: Bytes::from_static(input),
            ..Default::default()
        });
        let tx = Recovered::new_unchecked(tx, Address::with_last_byte(1));
        let mut inspector = PipelineInspector::new();
        let result = evm.transact_with_inspector(&tx, &mut inspector).unwrap();
        let success = result.commit().is_success();
        (success, inspector)
    }

    /// Deploy `initcode` with `gas_limit`.
    fn deploy(spec: SpecId, initcode: &'static [u8], gas_limit: u64) -> (bool, PipelineInspector) {
        run(
            spec,
            InMemoryDB::default(),
            TxKind::Create,
            initcode,
            gas_limit,
        )
    }

    fn output(inspector: PipelineInspector) -> Bytes {
        let (arena, _) = inspector.into_traces();
        arena.nodes()[0].trace.output.clone()
    }

    #[test]
    fn frontier_creation_without_gas_for_its_code_keeps_it_as_output() {
        // Enough to run the constructor (21000 + 276 calldata + 18), not
        // to deposit 100 bytes (20000).
        let (success, inspector) = deploy(SpecId::FRONTIER, RETURN_100, 22_000);
        assert!(success, "evm2 keeps the contract, without code");
        assert!(inspector.code_deposit_failed());
        assert_eq!(output(inspector), Bytes::from(vec![0u8; 100]));

        let (success, inspector) = deploy(SpecId::FRONTIER, RETURN_100, 100_000);
        assert!(success);
        assert!(!inspector.code_deposit_failed());
        assert_eq!(output(inspector), Bytes::from(vec![0u8; 100]));

        // Homestead fails the creation instead.
        let (success, inspector) = deploy(SpecId::HOMESTEAD, RETURN_100, 60_000);
        assert!(!success);
        assert!(!inspector.code_deposit_failed());
    }

    #[test]
    fn unpaid_return_length_is_not_allocated() {
        // PUSH4 2^31, PUSH1 0, RETURN: runs out of gas expanding memory; the
        // inspector must not read 2 GiB before that.
        let initcode = &[0x63, 0x80, 0x00, 0x00, 0x00, 0x60, 0x00, 0xf3];
        for spec in [SpecId::FRONTIER, SpecId::CANCUN] {
            let (success, inspector) = deploy(spec, initcode, 100_000);
            assert!(!success);
            assert!(!inspector.code_deposit_failed());
            assert!(output(inspector).is_empty());
        }
    }

    /// After Cancun a selfdestruct to itself changes nothing, and geth still
    /// traces it with the contract's balance.
    #[test]
    fn selfdestruct_to_itself_is_traced() {
        let contract = Address::with_last_byte(0x42);
        let mut db = InMemoryDB::default();
        // ADDRESS, SELFDESTRUCT.
        let code = evm2::bytecode::Bytecode::new_raw(Bytes::from_static(&[0x30, 0xff]));
        db.insert_account_info(
            &contract,
            AccountInfo::new(U256::from(7), 1, code.hash_slow(), Some(code)),
        );
        let (success, inspector) = run(SpecId::CANCUN, db, contract.into(), &[], 100_000);
        assert!(success);
        let (arena, _) = inspector.into_traces();
        let trace = &arena.nodes()[0].trace;
        assert_eq!(trace.selfdestruct_address(), Some(contract));
        assert_eq!(trace.selfdestruct_refund_target(), Some(contract));
        assert_eq!(trace.selfdestruct_transferred_value(), Some(U256::from(7)));
    }

    #[test]
    fn sstore_marks_its_frame() {
        let contract = Address::with_last_byte(0x42);
        let mut db = InMemoryDB::default();
        // SSTORE(0, 1), then STOP.
        let code = evm2::bytecode::Bytecode::new_raw(Bytes::from_static(&[
            0x60, 0x01, 0x60, 0x00, 0x55, 0x00,
        ]));
        db.insert_account_info(
            &contract,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
        );
        let (success, inspector) = run(SpecId::OSAKA, db, contract.into(), &[], 100_000);
        assert!(success);
        assert_eq!(inspector.into_traces().1, vec![true]);
    }
}
