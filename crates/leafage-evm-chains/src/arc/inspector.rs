//! Shows a tracer the calls a transaction asks for, not the messages Arc runs for them.

use super::{
    precompile::call_from::{gas_left_before_memory, is_call_from, SubcallChild},
    ArcEvmTypes,
};
use alloy::primitives::{Address, Log, U256};
use evm2::{
    interpreter::{InstrStop, Interpreter, Message, MessageKind, MessageResult},
    Evm, Inspector, InspectorConfig,
};

/// Forwards to `inner`, with five changes:
///
/// - A refused call or creation keeps the value and depth it asked for and reverts with Arc's
///   reason. The instruction that makes it revert is hidden.
/// - The child call of CallFrom takes the place of the CallFrom call.
/// - The gas a CallFrom child has left when it stops is noted, which
///   [`CallFromRunner`](super::precompile::call_from::CallFromRunner) does without an inspector.
/// - The transfer log of a precompile call is shown only if the call succeeds.
/// - A SELFDESTRUCT that changes nothing, of a contract from an earlier transaction to itself,
///   is not reported, as in the traces of the Arc node.
#[derive(Debug)]
pub struct ArcInspector<I> {
    inner: I,
    /// One entry for each CallFrom call that is running, with the result of its child.
    subcalls: Vec<Option<MessageResult<ArcEvmTypes>>>,
    /// The logs of the running precompile call, if it has a value.
    precompile_logs: Option<Vec<Log>>,
}

impl<I> ArcInspector<I> {
    pub fn new(inner: I) -> Self {
        Self {
            inner,
            subcalls: Vec::new(),
            precompile_logs: None,
        }
    }

    pub fn into_inner(self) -> I {
        self.inner
    }

    /// The message `inner` sees for `message`.
    fn requested(
        &self,
        interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        message: &Message<ArcEvmTypes>,
    ) -> Message<ArcEvmTypes> {
        let mut requested = message.clone();
        if let Some(value) = message.ext.requested_value {
            requested.value = value;
        }
        if let Some(depth) = message.ext.requested_depth {
            requested.depth = depth;
        }
        if let Some(call_target) = message.ext.requested_call_target {
            requested.call_target = call_target;
        }
        // A refused CallFrom call also shows the child it asks for, if its input has one.
        let refused_child =
            if message.ext.refusal.is_some() && is_call_from(interp.host(), &requested) {
                SubcallChild::decode(interp.host().message_input(message), message.gas_limit).ok()
            } else {
                None
            };
        if let Some(child) = message.ext.subcall.as_deref().or(refused_child.as_ref()) {
            requested.kind = MessageKind::Call;
            requested.caller = child.sender;
            requested.destination = child.target;
            requested.call_target = child.target;
            requested.input = child.data.clone().into();
            requested.gas_limit = child.gas_limit;
            requested.value = U256::ZERO;
        }
        // Every CallFrom around this message hides one level.
        requested.depth -= self.subcalls.len() as u16;
        requested
    }
}

/// Whether `message` is a CallFrom call that runs its child.
fn runs_subcall(message: &Message<ArcEvmTypes>) -> bool {
    message.ext.subcall.is_some()
}

impl<I: Inspector<ArcEvmTypes>> Inspector<ArcEvmTypes> for ArcInspector<I> {
    fn inspector_config(&self) -> InspectorConfig {
        // The gas a CallFrom child has left is read from its steps.
        if self.subcalls.is_empty() {
            self.inner.inspector_config()
        } else {
            InspectorConfig::new()
        }
    }

    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, ArcEvmTypes>) {
        self.inner.initialize_interp(interp);
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, ArcEvmTypes>) {
        if interp.message().ext.is_subcall_child {
            let gas_left = gas_left_before_memory(interp);
            interp.host().ext_mut().subcall_gas_before_memory = gas_left;
        }
        if interp.message().ext.refusal.is_none() {
            self.inner.step(interp);
        }
    }

    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, ArcEvmTypes>) {
        if interp.message().ext.is_subcall_child {
            match interp.result() {
                Ok(()) | Err(InstrStop::Reload) => {}
                Err(stop) => {
                    let gas_left = interp.gas().remaining();
                    let ext = interp.host().ext_mut();
                    ext.subcall_gas_left =
                        Some(if stop.is_out_of_gas() && stop != InstrStop::OutOfGas {
                            ext.subcall_gas_before_memory
                        } else {
                            gas_left
                        });
                }
            }
        }
        if interp.message().ext.refusal.is_none() {
            self.inner.step_end(interp);
        }
    }

    fn log(&mut self, log: &Log, host: &mut Evm<'_, ArcEvmTypes>) {
        match &mut self.precompile_logs {
            Some(logs) => logs.push(log.clone()),
            None => self.inner.log(log, host),
        }
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        message: &mut Message<ArcEvmTypes>,
    ) -> Option<MessageResult<ArcEvmTypes>> {
        if message.ext.is_subcall_child {
            return None;
        }
        let mut requested = self.requested(interp, message);
        let result = self.inner.call(interp, &mut requested);
        if runs_subcall(message) {
            self.subcalls.push(None);
        } else if !message.value.is_zero()
            && interp.host().precompiles().contains(&message.call_target)
        {
            self.precompile_logs = Some(Vec::new());
        }
        result
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        message: &Message<ArcEvmTypes>,
        result: &mut MessageResult<ArcEvmTypes>,
    ) {
        if message.ext.is_subcall_child {
            if let Some(child_result) = self.subcalls.last_mut() {
                *child_result = Some(result.clone());
            }
            return;
        }
        // The engine reports the transfer before the precompile runs.
        let precompile_logs = self.precompile_logs.take().unwrap_or_default();
        if result.is_success() {
            for log in &precompile_logs {
                self.inner.log(log, interp.host());
            }
        }
        let child_result = if runs_subcall(message) {
            self.subcalls.pop().flatten()
        } else {
            None
        };
        let mut rolled_back = false;
        let mut shown = match child_result {
            Some(mut child_result) => {
                // The child's own failure comes first. If CallFrom fails after its child
                // succeeded, the child's changes are gone too, so it counts as failed.
                rolled_back = child_result.is_success() && !result.is_success();
                if rolled_back {
                    child_result.stop = result.stop;
                }
                child_result
            }
            None => result.clone(),
        };
        let mut requested = self.requested(interp, message);
        requested.ext.subcall_rolled_back = rolled_back;
        self.inner.call_end(interp, &requested, &mut shown);
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        message: &mut Message<ArcEvmTypes>,
    ) -> Option<MessageResult<ArcEvmTypes>> {
        let mut requested = self.requested(interp, message);
        self.inner.create(interp, &mut requested)
    }

    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        message: &Message<ArcEvmTypes>,
        result: &mut MessageResult<ArcEvmTypes>,
    ) {
        let mut shown = result.clone();
        if let Some(refusal) = &message.ext.refusal {
            shown.stop = InstrStop::Revert;
            shown.output = refusal.output.clone();
        }
        let requested = self.requested(interp, message);
        self.inner.create_end(interp, &requested, &mut shown);
    }

    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut Evm<'_, ArcEvmTypes>,
    ) {
        let changes_nothing = contract == target
            && host
                .state_mut()
                .account(contract)
                .is_ok_and(|account| !account.is_created());
        if !changes_nothing {
            self.inner.selfdestruct(contract, target, value, host);
        }
    }
}
