//! Arbitrum interpreter frame runner and inspector wrapper for `evm2`.
//!
//! Tracks active frame callers (`callers_caller` for `ArbSys`), active non-delegate
//! contract frames (`open_contract_frames` for Stylus reentrancy), ApeChain contract
//! creation yield disabling (`ape_on_create`), and Stylus `0xef` step suppression /
//! synthetic `SSTORE` step forwarding.

use super::ArbitrumEvmTypes;
use crate::arbitrum::evm2::instructions::STYLUS_ENTRY_OPCODE;
use crate::arbitrum::precompile::ape_on_create;
use crate::arbitrum::stylus_prefix;
use alloy::primitives::{Address, Log, U256};
use core::ptr::NonNull;
use evm2::{
    interpreter::{InstrStop, Interpreter, Message, MessageKind, MessageResult},
    Evm, Inspector, InspectorConfig, InterpreterRunner,
};

/// Minimal step sink exposed to Stylus HostIOs (`SetTrieSlots`) while an
/// [`ArbitrumInspector`] is active.
pub(crate) trait StylusTraceSink {
    fn inspector_config(&self) -> InspectorConfig;
    fn step(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>);
    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>);
}

/// Non-owning pointer to the active [`StylusTraceSink`], installed only for the
/// synchronous duration of an inspected transaction on the current thread.
#[derive(Clone, Copy)]
pub(crate) struct StylusTraceSinkPtr(NonNull<dyn StylusTraceSink>);

// SAFETY: `StylusTraceSinkPtr` is `None` whenever `Evm` is at rest or sent across threads;
// it is populated only within a synchronous `Inspector` call tree on a single thread and
// cleared before the top-level inspected frame returns.
unsafe impl Send for StylusTraceSinkPtr {}
unsafe impl Sync for StylusTraceSinkPtr {}

impl StylusTraceSinkPtr {
    #[inline]
    pub(crate) fn from_mut(sink: &mut dyn StylusTraceSink) -> Self {
        let raw: *mut (dyn StylusTraceSink + '_) = sink;
        // SAFETY: The caller clears `stylus_trace_sink` in `call_end` / `create_end`
        // before `sink` expires.
        let erased: *mut (dyn StylusTraceSink + 'static) = unsafe { core::mem::transmute(raw) };
        Self(NonNull::new(erased).expect("non-null reference"))
    }

    /// # Safety
    /// Caller must ensure no concurrent borrow of the underlying inspector is active
    /// (in particular, drop the returned reference before calling `evm.execute_message`
    /// or `evm.log`).
    #[inline]
    pub(crate) unsafe fn as_ref(&self) -> &dyn StylusTraceSink {
        unsafe { self.0.as_ref() }
    }

    /// # Safety
    /// Caller must ensure no concurrent borrow of the underlying inspector is active
    /// and drop the mutable reference immediately after `step` / `step_end`.
    #[inline]
    pub(crate) unsafe fn as_mut(&mut self) -> &mut dyn StylusTraceSink {
        unsafe { self.0.as_mut() }
    }
}

#[inline]
fn counted_contract_address(kind: MessageKind, destination: Address) -> Option<Address> {
    if matches!(kind, MessageKind::DelegateCall | MessageKind::CallCode) {
        None
    } else {
        Some(destination)
    }
}

/// Uninspected interpreter runner installed on Arbitrum [`Evm`] instances.
#[derive(Clone, Copy, Debug, Default)]
pub struct ArbitrumRunner;

impl InterpreterRunner<ArbitrumEvmTypes> for ArbitrumRunner {
    fn run<'frame, 'host>(
        &self,
        interpreter: &mut Interpreter<'frame, 'host, ArbitrumEvmTypes>,
        host: &mut Evm<'host, ArbitrumEvmTypes>,
    ) -> Option<InstrStop> {
        let kind = interpreter.message().kind;
        let caller = interpreter.message().caller;
        let destination = interpreter.message().destination;
        let counted = counted_contract_address(kind, destination);

        host.ext_mut().frame_caller_stack.push(caller);
        if let Some(addr) = counted {
            host.ext_mut().exec.enter_contract_frame(addr);
        }

        if kind.is_create() && host.ext().exec.ape_yield() {
            if let Err(err) = ape_on_create(host, destination) {
                host.ext_mut().frame_caller_stack.pop();
                if let Some(addr) = counted {
                    host.ext_mut().exec.exit_contract_frame(addr);
                }
                return Some(interpreter.fail(err));
            }
        }

        let res = interpreter.run(host);

        host.ext_mut().frame_caller_stack.pop();
        if let Some(addr) = counted {
            host.ext_mut().exec.exit_contract_frame(addr);
        }

        Some(match res {
            Ok(stop) => stop,
            Err(err) => interpreter.fail(err),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct InspectedFrameEntry {
    entered_interpreter: bool,
    counted_address: Option<Address>,
    suppress_ef_step: bool,
}

/// Wraps any `evm2` [`Inspector`] (such as `TracingInspector`) with Arbitrum's
/// frame tracking, ApeChain creation hook, and Stylus `0xef` / `SSTORE` trace hooks.
#[derive(Debug)]
pub struct ArbitrumInspector<I> {
    inner: I,
    frames: Vec<InspectedFrameEntry>,
}

impl<I> ArbitrumInspector<I> {
    pub fn new(inner: I) -> Self {
        Self {
            inner,
            frames: Vec::new(),
        }
    }

    pub fn inner(&self) -> &I {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut I {
        &mut self.inner
    }

    pub fn into_inner(self) -> I {
        self.inner
    }

    #[inline]
    fn current_suppresses_ef(&self) -> bool {
        self.frames
            .last()
            .is_some_and(|entry| entry.suppress_ef_step)
    }

    #[inline]
    fn pop_frame_entry(&mut self, host: &mut Evm<'_, ArbitrumEvmTypes>) {
        if let Some(entry) = self.frames.pop() {
            if entry.entered_interpreter {
                host.ext_mut().frame_caller_stack.pop();
                if let Some(addr) = entry.counted_address {
                    host.ext_mut().exec.exit_contract_frame(addr);
                }
            }
        }
        if self.frames.is_empty() {
            host.ext_mut().stylus_trace_sink = None;
        }
    }
}

impl<I: Inspector<ArbitrumEvmTypes>> StylusTraceSink for ArbitrumInspector<I> {
    #[inline]
    fn inspector_config(&self) -> InspectorConfig {
        self.inner.inspector_config()
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>) {
        self.inner.step(interp);
    }

    #[inline]
    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>) {
        self.inner.step_end(interp);
    }
}

impl<I: Inspector<ArbitrumEvmTypes>> Inspector<ArbitrumEvmTypes> for ArbitrumInspector<I> {
    #[inline]
    fn inspector_config(&self) -> InspectorConfig {
        let cfg = self.inner.inspector_config();
        if self.current_suppresses_ef() {
            let old_steps = cfg.steps();
            if old_steps.contains(STYLUS_ENTRY_OPCODE) {
                let filtered = (0u8..=u8::MAX)
                    .filter(|&op| op != STYLUS_ENTRY_OPCODE && old_steps.contains(op))
                    .collect();
                return cfg.with_steps(filtered);
            }
        }
        cfg
    }

    fn initialize_interp(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>) {
        let kind = interp.message().kind;
        let caller = interp.message().caller;
        let destination = interp.message().destination;
        let counted = counted_contract_address(kind, destination);
        let is_classic = interp.host().config_spec_id().is_classic();
        let arbos_version = interp.host().ext().exec.current_arbos_version();
        let suppress_ef = !is_classic
            && !kind.is_create()
            && stylus_prefix::is_stylus_deployable(
                interp.message().code.original_byte_slice(),
                arbos_version,
            );

        if self.frames.is_empty() {
            // Standalone interpreter run without a preceding `call`/`create` hook.
            let sink_ptr = StylusTraceSinkPtr::from_mut(self);
            interp.host().ext_mut().stylus_trace_sink = Some(sink_ptr);
            self.frames.push(InspectedFrameEntry::default());
        }
        if let Some(top) = self.frames.last_mut() {
            top.entered_interpreter = true;
            top.counted_address = counted;
            top.suppress_ef_step = suppress_ef;
        }

        interp.host().ext_mut().frame_caller_stack.push(caller);
        if let Some(addr) = counted {
            interp.host().ext_mut().exec.enter_contract_frame(addr);
        }

        if kind.is_create() && interp.host().ext().exec.ape_yield() {
            if let Err(err) = ape_on_create(interp.host(), destination) {
                interp.fail(err);
                return;
            }
        }

        self.inner.initialize_interp(interp);
    }

    #[inline]
    fn step(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>) {
        self.inner.step(interp);
    }

    #[inline]
    fn step_end(&mut self, interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>) {
        self.inner.step_end(interp);
    }

    #[inline]
    fn log(&mut self, log: &Log, host: &mut Evm<'_, ArbitrumEvmTypes>) {
        self.inner.log(log, host);
    }

    fn call(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>,
        message: &mut Message<ArbitrumEvmTypes>,
    ) -> Option<MessageResult<ArbitrumEvmTypes>> {
        if self.frames.is_empty() {
            let sink_ptr = StylusTraceSinkPtr::from_mut(self);
            interp.host().ext_mut().stylus_trace_sink = Some(sink_ptr);
        }
        self.frames.push(InspectedFrameEntry::default());
        self.inner.call(interp, message)
    }

    fn call_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>,
        message: &Message<ArbitrumEvmTypes>,
        result: &mut MessageResult<ArbitrumEvmTypes>,
    ) {
        self.inner.call_end(interp, message, result);
        self.pop_frame_entry(interp.host());
    }

    fn create(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>,
        message: &mut Message<ArbitrumEvmTypes>,
    ) -> Option<MessageResult<ArbitrumEvmTypes>> {
        if self.frames.is_empty() {
            let sink_ptr = StylusTraceSinkPtr::from_mut(self);
            interp.host().ext_mut().stylus_trace_sink = Some(sink_ptr);
        }
        self.frames.push(InspectedFrameEntry::default());
        self.inner.create(interp, message)
    }

    fn create_end(
        &mut self,
        interp: &mut Interpreter<'_, '_, ArbitrumEvmTypes>,
        message: &Message<ArbitrumEvmTypes>,
        result: &mut MessageResult<ArbitrumEvmTypes>,
    ) {
        self.inner.create_end(interp, message, result);
        self.pop_frame_entry(interp.host());
    }

    fn selfdestruct(
        &mut self,
        contract: &Address,
        target: &Address,
        value: &U256,
        host: &mut Evm<'_, ArbitrumEvmTypes>,
    ) {
        self.inner.selfdestruct(contract, target, value, host);
    }
}
