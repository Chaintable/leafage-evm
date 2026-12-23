// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Captures full Arc logs and their execution-frame ordering.
//!
//! evm2 reports every log to its inspectors, also the transfer logs of calls and SELFDESTRUCT.
//! This inspector runs alongside `TracingInspector` and records where they fall between the
//! frames, without changing execution.

use alloy::primitives::Log;
use evm2::{
    interpreter::{Interpreter, Message, MessageResult},
    Evm, Inspector,
};
use leafage_evm_chains::arc::ArcEvmTypes;

// Ported from arc-node 830ad37, crates/debank-rpc/src/event_inspector.rs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CapturedMember {
    Call(usize),
    Event(usize),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapturedFrame {
    pub parent: Option<usize>,
    pub members: Vec<CapturedMember>,
    pub success: bool,
    /// The child call of CallFrom succeeded, but CallFrom failed after it and undid it.
    pub rolled_back_by_completion: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CapturedEvent {
    pub frame: usize,
    pub log: Log,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapturedEvents {
    pub frames: Vec<CapturedFrame>,
    pub events: Vec<CapturedEvent>,
    valid: bool,
}

impl CapturedEvents {
    pub fn validate(&self, expected_frames: usize) -> Result<(), String> {
        if !self.valid {
            return Err("event inspector observed an invalid frame stack".to_string());
        }
        if self.frames.len() != expected_frames {
            return Err(format!(
                "event inspector captured {} frames, tracing inspector captured {expected_frames}",
                self.frames.len()
            ));
        }
        Ok(())
    }

    pub fn successful_logs(&self) -> Vec<Log> {
        let mut frame_success = Vec::with_capacity(self.frames.len());
        for frame in &self.frames {
            let parent_success = frame
                .parent
                .and_then(|parent| frame_success.get(parent).copied())
                .unwrap_or(true);
            frame_success.push(parent_success && frame.success);
        }

        self.events
            .iter()
            .filter(|event| frame_success.get(event.frame).copied().unwrap_or(false))
            .map(|event| event.log.clone())
            .collect()
    }
}

impl CapturedFrame {
    pub(crate) fn raw_success(&self) -> bool {
        self.success || self.rolled_back_by_completion
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ArcEventInspector {
    captured: CapturedEvents,
    frame_stack: Vec<usize>,
}

impl Default for ArcEventInspector {
    fn default() -> Self {
        Self {
            captured: CapturedEvents {
                valid: true,
                ..Default::default()
            },
            frame_stack: Vec::new(),
        }
    }
}

impl ArcEventInspector {
    pub fn into_captured(mut self) -> CapturedEvents {
        if !self.frame_stack.is_empty() {
            self.captured.valid = false;
        }
        self.captured
    }

    fn push_frame(&mut self) {
        let parent = self.frame_stack.last().copied();
        let frame_id = self.captured.frames.len();
        if let Some(parent_id) = parent {
            if let Some(parent_frame) = self.captured.frames.get_mut(parent_id) {
                parent_frame.members.push(CapturedMember::Call(frame_id));
            } else {
                self.captured.valid = false;
            }
        }
        self.captured.frames.push(CapturedFrame {
            parent,
            ..Default::default()
        });
        self.frame_stack.push(frame_id);
    }

    fn finish_frame(&mut self, success: bool, rolled_back_by_completion: bool) {
        let Some(frame_id) = self.frame_stack.pop() else {
            self.captured.valid = false;
            return;
        };
        if let Some(frame) = self.captured.frames.get_mut(frame_id) {
            frame.success = success;
            frame.rolled_back_by_completion = rolled_back_by_completion;
        } else {
            self.captured.valid = false;
        }
    }

    fn push_event(&mut self, log: Log) {
        let Some(frame_id) = self.frame_stack.last().copied() else {
            self.captured.valid = false;
            return;
        };
        let event_id = self.captured.events.len();
        self.captured.events.push(CapturedEvent {
            frame: frame_id,
            log,
        });
        if let Some(frame) = self.captured.frames.get_mut(frame_id) {
            frame.members.push(CapturedMember::Event(event_id));
        } else {
            self.captured.valid = false;
        }
    }
}

impl Inspector<ArcEvmTypes> for ArcEventInspector {
    fn log(&mut self, log: &Log, _host: &mut Evm<'_, ArcEvmTypes>) {
        self.push_event(log.clone());
    }

    fn call(
        &mut self,
        _interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        _message: &mut Message<ArcEvmTypes>,
    ) -> Option<MessageResult<ArcEvmTypes>> {
        self.push_frame();
        None
    }

    fn call_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        message: &Message<ArcEvmTypes>,
        result: &mut MessageResult<ArcEvmTypes>,
    ) {
        self.finish_frame(result.is_success(), message.ext.subcall_rolled_back());
    }

    fn create(
        &mut self,
        _interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        _message: &mut Message<ArcEvmTypes>,
    ) -> Option<MessageResult<ArcEvmTypes>> {
        self.push_frame();
        None
    }

    fn create_end(
        &mut self,
        _interp: &mut Interpreter<'_, '_, ArcEvmTypes>,
        _message: &Message<ArcEvmTypes>,
        result: &mut MessageResult<ArcEvmTypes>,
    ) {
        self.finish_frame(result.is_success(), false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Address, LogData, B256};
    use evm2::interpreter::{opcode::OpCode, InstrStop};
    use evm2_inspectors::tracing::types::{
        CallKind, CallTrace, CallTraceNode, CallTraceStep, OpNaming, SelfdestructTrace,
    };

    use super::super::convert::build_debank_traces;
    use crate::pipeline::types::{addr_hex, PipelineTrace};

    fn log(byte: u8) -> Log {
        Log {
            address: Address::repeat_byte(byte),
            data: LogData::empty(),
        }
    }

    fn call_node(
        idx: usize,
        parent: Option<usize>,
        address: Address,
        success: bool,
        status: InstrStop,
        children: Vec<usize>,
    ) -> CallTraceNode {
        CallTraceNode {
            parent,
            children,
            idx,
            trace: CallTrace {
                success,
                status: Some(status),
                kind: CallKind::Call,
                address,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn sstore_step() -> CallTraceStep {
        CallTraceStep {
            pc: 0,
            op: OpCode::SSTORE,
            op_naming: OpNaming::Table,
            stack: None,
            push_stack: None,
            memory: None,
            gas_remaining: 0,
            gas_refund_counter: 0,
            storage_change: None,
            gas_cost: 0,
            state_gas_reservoir: None,
            status: None,
            extra: None,
        }
    }

    fn trace_for_address(traces: &[PipelineTrace], address: Address) -> &PipelineTrace {
        traces
            .iter()
            .find(|trace| trace.to_addr == addr_hex(&address))
            .unwrap()
    }

    #[test]
    fn failed_subtree_does_not_taint_successful_sibling() {
        let arena = vec![
            call_node(
                0,
                None,
                Address::repeat_byte(1),
                true,
                InstrStop::Stop,
                vec![1, 4],
            ),
            call_node(
                1,
                Some(0),
                Address::repeat_byte(2),
                false,
                InstrStop::Revert,
                vec![2, 3],
            ),
            call_node(
                2,
                Some(1),
                Address::repeat_byte(3),
                true,
                InstrStop::Stop,
                vec![],
            ),
            call_node(
                3,
                Some(1),
                Address::repeat_byte(4),
                false,
                InstrStop::OutOfGas,
                vec![],
            ),
            call_node(
                4,
                Some(0),
                Address::repeat_byte(5),
                true,
                InstrStop::Stop,
                vec![],
            ),
        ];
        let logs = [log(2), log(3), log(5)];
        let captured = CapturedEvents {
            frames: vec![
                CapturedFrame {
                    parent: None,
                    members: vec![CapturedMember::Call(1), CapturedMember::Call(4)],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![
                        CapturedMember::Event(0),
                        CapturedMember::Call(2),
                        CapturedMember::Call(3),
                    ],
                    success: false,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(1),
                    members: vec![CapturedMember::Event(1)],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(1),
                    members: vec![],
                    success: false,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![CapturedMember::Event(2)],
                    success: true,
                    ..Default::default()
                },
            ],
            events: logs
                .iter()
                .cloned()
                .enumerate()
                .map(|(event, log)| CapturedEvent {
                    frame: [1, 2, 4][event],
                    log,
                })
                .collect(),
            valid: true,
        };

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), arena, captured, &mut 0).unwrap();

        assert_eq!(traces.len(), 2);
        assert!(trace_for_address(&traces, Address::repeat_byte(1))
            .error
            .is_empty());
        assert!(trace_for_address(&traces, Address::repeat_byte(5))
            .error
            .is_empty());
        assert_eq!(error_traces.len(), 3);
        assert_eq!(
            trace_for_address(&error_traces, Address::repeat_byte(2)).error,
            "Reverted"
        );
        assert_eq!(
            trace_for_address(&error_traces, Address::repeat_byte(3)).error,
            "parent call failed"
        );
        assert_eq!(
            trace_for_address(&error_traces, Address::repeat_byte(4)).error,
            "Out of gas"
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].contract_id, addr_hex(&logs[2].address));
        assert_eq!(
            events[0].parent_trace_id,
            trace_for_address(&traces, Address::repeat_byte(5)).id
        );
        assert_eq!(events[0].idx, 0);
        assert_eq!(error_events.len(), 2);
        assert_eq!(error_events[0].contract_id, addr_hex(&logs[0].address));
        assert_eq!(
            error_events[0].parent_trace_id,
            trace_for_address(&error_traces, Address::repeat_byte(2)).id
        );
        assert_eq!(error_events[1].contract_id, addr_hex(&logs[1].address));
        assert_eq!(
            error_events[1].parent_trace_id,
            trace_for_address(&error_traces, Address::repeat_byte(3)).id
        );
        assert!(error_events.iter().all(|event| event.idx == 0));
    }

    // Defensive coverage for any arena node that is not attached to its parent. Standard
    // precompiles are attached in the current Arc configuration, so this shape is synthetic.
    #[test]
    fn hidden_failed_frame_taints_visible_descendant() {
        let root = call_node(
            0,
            None,
            Address::repeat_byte(1),
            true,
            InstrStop::Stop,
            vec![],
        );
        let mut hidden = call_node(
            1,
            Some(0),
            Address::repeat_byte(2),
            false,
            InstrStop::Revert,
            vec![2],
        );
        hidden.trace.maybe_precompile = Some(true);
        let descendant = call_node(
            2,
            Some(1),
            Address::repeat_byte(3),
            true,
            InstrStop::Stop,
            vec![],
        );
        let arena = vec![root, hidden, descendant];
        let descendant_log = log(3);
        let captured = CapturedEvents {
            frames: vec![
                CapturedFrame {
                    parent: None,
                    members: vec![CapturedMember::Call(1)],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![CapturedMember::Call(2)],
                    success: false,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(1),
                    members: vec![CapturedMember::Event(0)],
                    success: true,
                    ..Default::default()
                },
            ],
            events: vec![CapturedEvent {
                frame: 2,
                log: descendant_log.clone(),
            }],
            valid: true,
        };

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), arena, captured, &mut 0).unwrap();

        assert_eq!(traces.len(), 1);
        assert_eq!(traces[0].to_addr, addr_hex(&Address::repeat_byte(1)));
        assert_eq!(error_traces.len(), 1);
        assert_eq!(error_traces[0].to_addr, addr_hex(&Address::repeat_byte(3)));
        assert_eq!(error_traces[0].error, "parent call failed");
        assert_eq!(error_traces[0].trace_address, vec![0]);
        assert_eq!(error_traces[0].parent_trace_id, traces[0].id);
        assert!(events.is_empty());
        assert_eq!(error_events.len(), 1);
        assert_eq!(
            error_events[0].contract_id,
            addr_hex(&descendant_log.address)
        );
        assert_eq!(error_events[0].parent_trace_id, error_traces[0].id);
        assert_eq!(error_events[0].idx, 0);
    }

    #[test]
    fn successful_logs_follow_emission_order_and_filter_failed_frames() {
        let mut inspector = ArcEventInspector::default();
        inspector.push_frame();
        inspector.push_event(log(1));
        inspector.push_frame();
        inspector.push_event(log(2));
        inspector.finish_frame(false, false);
        inspector.push_event(log(3));
        inspector.finish_frame(true, false);

        let captured = inspector.into_captured();
        assert!(captured.validate(2).is_ok());
        assert_eq!(captured.successful_logs(), vec![log(1), log(3)]);
    }

    #[test]
    fn incomplete_frame_stack_is_rejected() {
        let mut inspector = ArcEventInspector::default();
        inspector.push_frame();
        assert!(inspector.into_captured().validate(1).is_err());
    }

    #[test]
    fn builder_flattens_hidden_precompile_events_without_losing_order_or_emitter() {
        let mut arena = vec![CallTraceNode {
            children: vec![2],
            trace: CallTrace {
                success: true,
                status: Some(InstrStop::Return),
                kind: CallKind::Call,
                address: Address::repeat_byte(0x10),
                ..Default::default()
            },
            ..Default::default()
        }];
        arena.push(CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                success: true,
                status: Some(InstrStop::Return),
                kind: CallKind::Call,
                address: Address::repeat_byte(0x20),
                maybe_precompile: Some(true),
                ..Default::default()
            },
            ..Default::default()
        });
        arena.push(CallTraceNode {
            parent: Some(0),
            idx: 2,
            trace: CallTrace {
                success: false,
                status: Some(InstrStop::Revert),
                kind: CallKind::Call,
                address: Address::repeat_byte(0x30),
                ..Default::default()
            },
            ..Default::default()
        });

        let logs = [log(1), log(2), log(3), log(4)];
        let captured = CapturedEvents {
            frames: vec![
                CapturedFrame {
                    parent: None,
                    members: vec![
                        CapturedMember::Event(0),
                        CapturedMember::Call(1),
                        CapturedMember::Call(2),
                        CapturedMember::Event(3),
                    ],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![CapturedMember::Event(1)],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![CapturedMember::Event(2)],
                    success: false,
                    ..Default::default()
                },
            ],
            events: logs
                .iter()
                .cloned()
                .enumerate()
                .map(|(frame, log)| CapturedEvent {
                    frame: [0, 1, 2, 0][frame],
                    log,
                })
                .collect(),
            valid: true,
        };

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), arena, captured, &mut 0).unwrap();

        assert_eq!(traces.len(), 1);
        assert_eq!(error_traces.len(), 1);
        assert_eq!(error_traces[0].trace_address, vec![0]);
        assert_eq!(error_traces[0].pos_in_parent_trace, 2);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].contract_id, addr_hex(&logs[0].address));
        assert_eq!(events[0].pos_in_parent_trace, 0);
        assert_eq!(events[1].contract_id, addr_hex(&logs[1].address));
        assert_eq!(events[1].pos_in_parent_trace, 1);
        assert_eq!(events[2].contract_id, addr_hex(&logs[3].address));
        assert_eq!(events[2].pos_in_parent_trace, 3);
        assert_eq!(
            events.iter().map(|event| event.idx).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(error_events.len(), 1);
        assert_eq!(error_events[0].contract_id, addr_hex(&logs[2].address));
        assert_eq!(error_events[0].idx, 0);
    }

    #[test]
    fn builder_puts_hidden_failure_before_event_and_selfdestruct() {
        let selfdestruct_address = Address::repeat_byte(0x11);
        let refund_target = Address::repeat_byte(0x22);
        let transferred_value = alloy::primitives::U256::from(3);
        let mut arena = vec![CallTraceNode {
            trace: CallTrace {
                success: true,
                status: Some(InstrStop::SelfDestruct),
                kind: CallKind::Call,
                address: Address::repeat_byte(0x10),
                selfdestruct: Some(Box::new(SelfdestructTrace {
                    address: Some(selfdestruct_address),
                    refund_target: Some(refund_target),
                    transferred_value: Some(transferred_value),
                })),
                ..Default::default()
            },
            ..Default::default()
        }];
        arena.push(CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                success: false,
                status: Some(InstrStop::Revert),
                kind: CallKind::Call,
                address: Address::repeat_byte(0x20),
                maybe_precompile: Some(true),
                ..Default::default()
            },
            ..Default::default()
        });

        let failed_log = log(1);
        let root_log = log(2);
        let captured = CapturedEvents {
            frames: vec![
                CapturedFrame {
                    parent: None,
                    members: vec![CapturedMember::Call(1), CapturedMember::Event(1)],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![CapturedMember::Event(0)],
                    success: false,
                    ..Default::default()
                },
            ],
            events: vec![
                CapturedEvent {
                    frame: 1,
                    log: failed_log,
                },
                CapturedEvent {
                    frame: 0,
                    log: root_log,
                },
            ],
            valid: true,
        };

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), arena, captured, &mut 0).unwrap();

        assert!(error_traces.is_empty());
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0].subtraces, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].pos_in_parent_trace, 1);
        assert_eq!(error_events.len(), 1);
        assert_eq!(error_events[0].pos_in_parent_trace, 0);
        assert_eq!(error_events[0].idx, 0);

        let suicide = &traces[1];
        assert_eq!(suicide.call_create_type, "suicide");
        assert_eq!(suicide.from_addr, addr_hex(&selfdestruct_address));
        assert_eq!(suicide.to_addr, addr_hex(&refund_target));
        assert_eq!(suicide.value, transferred_value);
        assert_eq!(suicide.pos_in_parent_trace, 2);
        assert_eq!(suicide.trace_address, vec![0]);
    }

    #[test]
    fn successful_child_storage_change_propagates_through_failed_parent() {
        let mut arena = vec![CallTraceNode {
            children: vec![1],
            trace: CallTrace {
                success: false,
                status: Some(InstrStop::Revert),
                kind: CallKind::Call,
                ..Default::default()
            },
            ..Default::default()
        }];
        arena.push(CallTraceNode {
            parent: Some(0),
            children: vec![2],
            idx: 1,
            trace: CallTrace {
                success: true,
                status: Some(InstrStop::Return),
                kind: CallKind::Call,
                steps: vec![sstore_step()],
                ..Default::default()
            },
            ..Default::default()
        });
        arena.push(CallTraceNode {
            parent: Some(1),
            idx: 2,
            trace: CallTrace {
                success: false,
                status: Some(InstrStop::OutOfGas),
                kind: CallKind::Call,
                ..Default::default()
            },
            ..Default::default()
        });
        let captured = CapturedEvents {
            frames: vec![
                CapturedFrame {
                    parent: None,
                    members: vec![CapturedMember::Call(1)],
                    success: false,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![CapturedMember::Call(2)],
                    success: true,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(1),
                    members: vec![],
                    success: false,
                    ..Default::default()
                },
            ],
            events: vec![],
            valid: true,
        };

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), arena, captured, &mut 0).unwrap();

        assert!(traces.is_empty());
        assert!(events.is_empty());
        assert!(error_events.is_empty());
        assert_eq!(error_traces.len(), 3);
        assert_eq!(error_traces[0].error, "Reverted");
        assert_eq!(error_traces[1].error, "parent call failed");
        assert_eq!(error_traces[2].error, "Out of gas");
        assert!(error_traces[0].storage_change);
        assert!(error_traces[1].self_storage_change);
    }

    #[test]
    fn selfdestruct_under_failed_parent_has_parent_error() {
        let refund_target = Address::repeat_byte(0x22);
        let mut arena = vec![CallTraceNode {
            children: vec![1],
            trace: CallTrace {
                success: false,
                status: Some(InstrStop::Revert),
                kind: CallKind::Call,
                ..Default::default()
            },
            ..Default::default()
        }];
        arena.push(CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                success: true,
                status: Some(InstrStop::SelfDestruct),
                kind: CallKind::Call,
                selfdestruct: Some(Box::new(SelfdestructTrace {
                    address: Some(Address::repeat_byte(0x11)),
                    refund_target: Some(refund_target),
                    transferred_value: None,
                })),
                ..Default::default()
            },
            ..Default::default()
        });
        let captured = CapturedEvents {
            frames: vec![
                CapturedFrame {
                    parent: None,
                    members: vec![CapturedMember::Call(1)],
                    success: false,
                    ..Default::default()
                },
                CapturedFrame {
                    parent: Some(0),
                    members: vec![],
                    success: true,
                    ..Default::default()
                },
            ],
            events: vec![],
            valid: true,
        };

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), arena, captured, &mut 0).unwrap();

        assert!(traces.is_empty());
        assert!(events.is_empty());
        assert!(error_events.is_empty());
        assert_eq!(error_traces.len(), 3);
        let suicide = error_traces
            .iter()
            .find(|trace| trace.call_create_type == "suicide")
            .unwrap();
        assert_eq!(suicide.to_addr, addr_hex(&refund_target));
        assert_eq!(suicide.error, "parent call failed");
    }
    /// A frame that ran and logged under a caller which then logs the same. The caller's trace
    /// and event succeed, the child's fail.
    fn check_failed_child_with_repeated_log(
        child_stop: InstrStop,
        rolled_back: bool,
        child_error: &str,
    ) {
        let repeated_log = log(0x42);
        let mut inspector = ArcEventInspector::default();
        inspector.push_frame();
        inspector.push_frame();
        inspector.push_event(repeated_log.clone());
        inspector.finish_frame(false, rolled_back);
        inspector.push_event(repeated_log.clone());
        inspector.finish_frame(true, false);

        let captured = inspector.into_captured();
        assert!(captured.validate(2).is_ok());
        assert_eq!(captured.events.len(), 2);
        assert_eq!(captured.successful_logs(), vec![repeated_log.clone()]);

        let mut child = call_node(
            1,
            Some(0),
            Address::repeat_byte(2),
            false,
            child_stop,
            vec![],
        );
        child.trace.steps.push(sstore_step());
        let nodes = vec![
            call_node(
                0,
                None,
                Address::repeat_byte(1),
                true,
                InstrStop::Stop,
                vec![1],
            ),
            child,
        ];

        let (traces, error_traces, events, error_events) =
            build_debank_traces(B256::repeat_byte(0xaa), nodes, captured, &mut 0).unwrap();

        assert_eq!(traces.len(), 1);
        assert!(!traces[0].storage_change);
        assert_eq!(error_traces.len(), 1);
        assert_eq!(error_traces[0].error, child_error);
        assert!(error_traces[0].self_storage_change);
        assert!(error_traces[0].storage_change);
        assert_eq!(events.len(), 1);
        assert_eq!(error_events.len(), 1);
        assert_eq!(events[0].contract_id, addr_hex(&repeated_log.address));
        assert_eq!(error_events[0].contract_id, addr_hex(&repeated_log.address));
        assert_eq!(events[0].parent_trace_id, traces[0].id);
        assert_eq!(error_events[0].parent_trace_id, error_traces[0].id);
    }

    #[test]
    fn child_undone_by_call_from_reports_a_failed_parent() {
        check_failed_child_with_repeated_log(InstrStop::PrecompileOOG, true, "parent call failed");
    }

    #[test]
    fn ordinary_child_revert_keeps_error_event_when_parent_repeats_the_log() {
        check_failed_child_with_repeated_log(InstrStop::Revert, false, "Reverted");
    }
}
