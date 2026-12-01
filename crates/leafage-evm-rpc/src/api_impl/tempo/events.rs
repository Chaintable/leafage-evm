//! Receipt logs include handler events emitted outside the inspected call frames.
//! Match retained frame events in order while preserving the writer's root positions.
use crate::api_impl::utils::{build_trace_node, DebankTraceNode, DebankTraceOrLog};
use alloy::primitives::{Address, Bytes, Log, B256};
use leafage_evm_types::{DebankEvent, DebankID, DebankTrace};
use revm_inspectors::tracing::{types::CallLog, CallTraceArena};
use std::collections::{HashMap, VecDeque};

#[derive(Default)]
pub(in crate::api_impl) struct SimulationTraces {
    pub traces: Vec<DebankTrace>,
    pub events: Vec<DebankEvent>,
    pub error_traces: Vec<DebankTrace>,
    pub error_events: Vec<DebankEvent>,
}

fn visit(
    node: DebankTraceNode,
    failed: bool,
    traces: &mut SimulationTraces,
    candidates: &mut Vec<(bool, DebankEvent)>,
) {
    if failed {
        traces.error_traces.push(node.trace);
    } else {
        traces.traces.push(node.trace);
    }
    for item in node.children {
        match item {
            DebankTraceOrLog::Log(event) => candidates.push((!failed, event)),
            DebankTraceOrLog::Trace(child) => {
                let reverted = failed || !child.success;
                visit(child, reverted, traces, candidates);
            }
        }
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

pub(in crate::api_impl) fn from_receipt(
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
    if let Some(root) = nodes.first() {
        let root = build_trace_node(tx_hash, String::new(), 0, root, &nodes, true);
        root_id.clone_from(&root.trace.id);
        root_position = root.children.len();
        // Tempo AA's synthetic root has no frame status. The receipt decides it.
        visit(root, !success, &mut out, &mut candidates);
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
