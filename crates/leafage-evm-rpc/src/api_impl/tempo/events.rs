//! Receipt logs include handler events emitted outside the inspected call frames.
//! Match retained frame events in order while preserving the writer's root positions.
use alloy::primitives::{Address, Bytes, Log, B256};
use leafage_evm_types::{DebankEvent, DebankID, DebankSingleSimulateResult, DebankTrace};
use revm::context::result::{ExecutionResult, HaltReason};
use revm_inspectors::tracing::{
    types::{CallLog, CallTraceNode, TraceMemberOrder},
    CallTraceArena,
};
use std::collections::{HashMap, VecDeque};

#[derive(Default)]
struct SimulationTraces {
    pub traces: Vec<DebankTrace>,
    pub events: Vec<DebankEvent>,
    pub error_traces: Vec<DebankTrace>,
    pub error_events: Vec<DebankEvent>,
}

/// Emit frames in call order and collect their logs in execution order.
struct ReceiptFrames<'a> {
    tx_hash: B256,
    nodes: &'a [CallTraceNode],
    out: &'a mut SimulationTraces,
    candidates: &'a mut Vec<(bool, DebankEvent)>,
}

impl ReceiptFrames<'_> {
    fn traces(&mut self, failed: bool) -> &mut Vec<DebankTrace> {
        if failed {
            &mut self.out.error_traces
        } else {
            &mut self.out.traces
        }
    }

    fn visit(
        &mut self,
        index: usize,
        parent_id: &str,
        position: usize,
        failed: bool,
    ) -> (bool, usize) {
        let node = &self.nodes[index];
        let mut trace = DebankTrace::from(node);
        trace.tx_id = self.tx_hash;
        trace.parent_trace_id = parent_id.to_owned();
        trace.pos_in_parent_trace = position;
        trace.id = trace.debank_id();
        let id = trace.id.clone();
        let mut storage_change = trace.storage_change;
        let traces = self.traces(failed);
        let trace_index = traces.len();
        traces.push(trace);

        let mut child_position = 0;
        for member in &node.ordering {
            match member {
                TraceMemberOrder::Call(i) => {
                    let child = node.children[*i];
                    let success = self.nodes[child].trace.success;
                    let (child_change, _) =
                        self.visit(child, &id, child_position, failed || !success);
                    storage_change |= success && child_change;
                }
                TraceMemberOrder::Log(i) => {
                    let mut event = DebankEvent::from(&node.logs[*i]);
                    event.tx_id = self.tx_hash;
                    event.parent_trace_id.clone_from(&id);
                    event.pos_in_parent_trace = child_position;
                    event.id = event.debank_id();
                    self.candidates.push((!failed, event));
                }
                _ => continue,
            }
            child_position += 1;
        }
        self.traces(failed)[trace_index].storage_change = storage_change;
        (storage_change, child_position)
    }
}

fn payload(event: &DebankEvent) -> (Address, &str, &[String], &Bytes) {
    (
        event.contract_id,
        &event.selector,
        &event.topics,
        &event.data,
    )
}

pub(super) fn simulation_result(
    tx_hash: B256,
    arena: CallTraceArena,
    execution: ExecutionResult<HaltReason>,
    next_log_index: &mut u32,
) -> DebankSingleSimulateResult {
    let output = from_receipt(
        tx_hash,
        arena,
        execution.is_success(),
        execution.logs(),
        next_log_index,
    );
    DebankSingleSimulateResult {
        traces: output.traces,
        events: output.events,
        error_traces: Some(output.error_traces),
        error_events: Some(output.error_events),
        ..execution.into()
    }
}

fn from_receipt(
    tx_hash: B256,
    arena: CallTraceArena,
    success: bool,
    logs: &[Log],
    next_log_index: &mut u32,
) -> SimulationTraces {
    let nodes = arena.into_nodes();
    let mut out = SimulationTraces::default();
    let mut candidates = Vec::new();
    let mut root_id = String::new();
    let mut root_position = 0;
    if !nodes.is_empty() {
        let mut frames = ReceiptFrames {
            tx_hash,
            nodes: &nodes,
            out: &mut out,
            candidates: &mut candidates,
        };
        // Tempo AA's synthetic root has no frame status. The receipt decides it.
        (_, root_position) = frames.visit(0, "", 0, !success);
        root_id.clone_from(&frames.traces(!success)[0].id);
    }
    let mut indices = HashMap::<_, VecDeque<usize>>::new();
    for (i, (eligible, event)) in candidates.iter().enumerate() {
        if *eligible {
            indices.entry(payload(event)).or_default().push_back(i);
        }
    }
    // Match before assigning indices. A reverted frame must never steal a
    // same-payload receipt log from a successful frame.
    let persisted: Vec<_> = logs
        .iter()
        .cloned()
        .map(CallLog::from)
        .map(|log| DebankEvent::from(&log))
        .collect();
    let mut matches = Vec::new();
    let mut first_candidate = 0;
    for (receipt_index, event) in persisted.iter().enumerate() {
        if let Some(queue) = indices.get_mut(&payload(event)) {
            while queue.front().is_some_and(|i| *i < first_candidate) {
                queue.pop_front();
            }
            if let Some(i) = queue.pop_front() {
                matches.push((receipt_index, i));
                first_candidate = i + 1;
            }
        }
    }
    let mut root_event = |mut event: DebankEvent| {
        event.tx_id = tx_hash;
        event.parent_trace_id.clone_from(&root_id);
        event.pos_in_parent_trace = root_position;
        root_position += 1;
        event.id = event.debank_id();
        event
    };
    let mut persisted = persisted.into_iter().enumerate().peekable();
    let mut candidates = candidates
        .into_iter()
        .map(|(_, e)| e)
        .enumerate()
        .peekable();
    for (receipt_i, candidate_i) in matches {
        while persisted.peek().is_some_and(|(i, _)| *i < receipt_i) {
            let (_, event) = persisted.next().unwrap();
            push_receipt(&mut out.events, root_event(event), next_log_index);
        }
        while candidates.peek().is_some_and(|(i, _)| *i < candidate_i) {
            let (_, mut event) = candidates.next().unwrap();
            event.log_index = Some(*next_log_index);
            out.error_events.push(event);
        }
        persisted.next();
        let (_, event) = candidates.next().unwrap();
        push_receipt(&mut out.events, event, next_log_index);
    }
    for (_, mut event) in candidates {
        event.log_index = Some(*next_log_index);
        out.error_events.push(event);
    }
    for (_, event) in persisted {
        push_receipt(&mut out.events, root_event(event), next_log_index);
    }
    if !success {
        out.error_events.append(&mut out.events);
    }
    out
}

fn push_receipt(events: &mut Vec<DebankEvent>, mut event: DebankEvent, index: &mut u32) {
    event.log_index = Some(*index);
    *index += 1;
    events.push(event);
}
