//! evm2 results, errors and traces in the forms the RPCs report.
//!
//! Halts and transaction errors are mapped to their revm counterparts, so
//! error codes and messages follow the same rules on both engines.

use crate::api_impl::core::ToJsonRpcError;
use crate::api_impl::engine::{ExecError, ExecOutcome};
use crate::api_impl::revm_engine::{estimate_tx_error, halt_info};
use crate::error::rpc_error_with_code;
use evm2::interpreter::InstrStop;
use evm2::registry::HandlerError;
use evm2::TxResultExt;
use evm2_inspectors::tracing::types::{CallTraceNode, TraceMemberOrder};
use evm2_inspectors::tracing::CallTraceArena;
use leafage_evm_types::{DebankErrorCode, DebankID, DebankEvent, DebankTrace, H256};
use revm::context::result::{HaltReason, InvalidTransaction, OutOfGasError};

const SSTORE: u8 = 0x55;

/// The revm halt for an evm2 stop; `None` for stops that are not halts.
pub(crate) fn halt_reason(stop: InstrStop) -> Option<HaltReason> {
    use InstrStop as S;
    Some(match stop {
        S::OutOfGas => HaltReason::OutOfGas(OutOfGasError::Basic),
        S::MemoryOOG => HaltReason::OutOfGas(OutOfGasError::Memory),
        S::MemoryLimitOOG => HaltReason::OutOfGas(OutOfGasError::MemoryLimit),
        S::PrecompileOOG => HaltReason::OutOfGas(OutOfGasError::Precompile),
        S::InvalidOperandOOG => HaltReason::OutOfGas(OutOfGasError::InvalidOperand),
        S::ReentrancySentryOOG => HaltReason::OutOfGas(OutOfGasError::ReentrancySentry),
        S::OpcodeNotFound | S::InvalidImmediateEncoding => HaltReason::OpcodeNotFound,
        S::InvalidFEOpcode => HaltReason::InvalidFEOpcode,
        S::InvalidJump => HaltReason::InvalidJump,
        S::NotActivated => HaltReason::NotActivated,
        S::StackUnderflow => HaltReason::StackUnderflow,
        S::StackOverflow => HaltReason::StackOverflow,
        S::OutOfOffset => HaltReason::OutOfOffset,
        S::CreateCollision => HaltReason::CreateCollision,
        S::PrecompileError => HaltReason::PrecompileError,
        S::NonceOverflow => HaltReason::NonceOverflow,
        S::CreateContractSizeLimit => HaltReason::CreateContractSizeLimit,
        S::CreateContractStartingWithEF => HaltReason::CreateContractStartingWithEF,
        S::CreateInitCodeSizeLimit => HaltReason::CreateInitCodeSizeLimit,
        S::StateChangeDuringStaticCall => HaltReason::StateChangeDuringStaticCall,
        S::CallNotAllowedInsideStatic => HaltReason::CallNotAllowedInsideStatic,
        S::OutOfFunds => HaltReason::OutOfFunds,
        S::CallTooDeep => HaltReason::CallTooDeep,
        _ => return None,
    })
}

pub(crate) fn outcome<E>(result: TxResultExt<E>) -> Result<ExecOutcome, ExecError> {
    let gas_used = result.tx_gas_used();
    if result.is_success() {
        return Ok(ExecOutcome::Success {
            gas_used,
            refunded: result.refunded,
            output: result.output,
            logs: result.logs,
        });
    }
    if result.is_revert() {
        return Ok(ExecOutcome::Revert {
            gas_used,
            output: result.output,
        });
    }
    match halt_reason(result.stop) {
        Some(reason) => Ok(ExecOutcome::Halt {
            gas_used,
            halt: halt_info(&reason),
        }),
        None => Err(ExecError::request(rpc_error_with_code(
            DebankErrorCode::EvmFailed as i32,
            format!("unexpected stop: {:?}", result.stop),
        ))),
    }
}

/// The revm rejection for an evm2 one, for the checks both engines share.
fn invalid_transaction(err: &HandlerError) -> InvalidTransaction {
    use HandlerError as E;
    match err {
        E::InvalidNonce { expected, got } if got > expected => InvalidTransaction::NonceTooHigh {
            tx: *got,
            state: *expected,
        },
        E::InvalidNonce { expected, got } => InvalidTransaction::NonceTooLow {
            tx: *got,
            state: *expected,
        },
        E::InvalidChainId { .. } => InvalidTransaction::InvalidChainId,
        E::MissingChainId => InvalidTransaction::MissingChainId,
        E::IntrinsicGasTooLow { required, got } => {
            InvalidTransaction::CallGasCostMoreThanGasLimit {
                initial_gas: *required,
                gas_limit: *got,
            }
        }
        E::GasLimitBelowFloor { required, got } => InvalidTransaction::GasFloorMoreThanGasLimit {
            gas_floor: *required,
            gas_limit: *got,
        },
        E::InsufficientFunds { fee, balance } => InvalidTransaction::LackOfFundForMaxFee {
            fee: Box::new(*fee),
            balance: Box::new(*balance),
        },
        E::RejectCallerWithCode => InvalidTransaction::RejectCallerWithCode,
        E::NonceOverflow => InvalidTransaction::NonceOverflowInTransaction,
        E::GasLimitMoreThanBlock { .. } => InvalidTransaction::CallerGasLimitMoreThanBlock,
        E::TxGasLimitGreaterThanCap { gas_limit, cap } => {
            InvalidTransaction::TxGasLimitGreaterThanCap {
                gas_limit: *gas_limit,
                cap: *cap,
            }
        }
        E::CreateInitCodeSizeLimit { .. } => InvalidTransaction::CreateInitCodeSizeLimit,
        E::FeeCapLessThanBaseFee { .. } => InvalidTransaction::GasPriceLessThanBasefee,
        E::EmptyAuthorizationList => InvalidTransaction::EmptyAuthorizationList,
        E::BlobFeeCapLessThanBlobBaseFee {
            max_fee_per_blob_gas,
            blob_base_fee,
        } => InvalidTransaction::BlobGasPriceGreaterThanMax {
            block_blob_gas_price: blob_base_fee.saturating_to(),
            tx_max_fee_per_blob_gas: max_fee_per_blob_gas.saturating_to(),
        },
        E::EmptyBlobs => InvalidTransaction::EmptyBlobs,
        E::TooManyBlobs { have, max } => InvalidTransaction::TooManyBlobs {
            have: *have,
            max: *max,
        },
        E::BlobVersionNotSupported => InvalidTransaction::BlobVersionNotSupported,
        E::PriorityFeeGreaterThanMaxFee => InvalidTransaction::PriorityFeeGreaterThanMaxFee,
        // No revm counterpart: reported as an invalid transaction with evm2's message.
        e => InvalidTransaction::Str(e.to_string().into()),
    }
}

/// A transaction evm2 did not execute. `external` converts the chain's own
/// errors.
pub(crate) fn handler_error(
    err: HandlerError,
    external: impl FnOnce(&HandlerError) -> ExecError,
) -> ExecError {
    match &err {
        HandlerError::Database(e) => ExecError::request(rpc_error_with_code(
            DebankErrorCode::DataBaseFailed as i32,
            e.to_string(),
        )),
        HandlerError::Fatal(e) => ExecError::request(rpc_error_with_code(
            DebankErrorCode::EvmFailed as i32,
            e.to_string(),
        )),
        HandlerError::External(_) => external(&err),
        _ => {
            let invalid = invalid_transaction(&err);
            ExecError {
                rpc: invalid.to_rpc_error(),
                call_scoped: true,
                estimate: Some(estimate_tx_error(&invalid)),
            }
        }
    }
}

enum TraceOrLog {
    Trace(Node),
    Log(DebankEvent),
}

struct Node {
    trace: DebankTrace,
    children: Vec<TraceOrLog>,
}

fn debank_trace(node: &CallTraceNode) -> DebankTrace {
    let trace = &node.trace;
    let kind = trace.kind.to_string();
    let mut debank = DebankTrace {
        from_addr: trace.caller,
        gas_limit: trace.gas_limit,
        input: trace.data.clone(),
        to_addr: trace.address,
        value: trace.value,
        gas_used: trace.gas_used,
        output: trace.output.clone(),
        call_create_type: if trace.kind.is_any_create() {
            "create".to_string()
        } else {
            "call".to_string()
        },
        call_type: if trace.kind.is_any_create() {
            "".to_string()
        } else {
            kind
        },
        ..Default::default()
    };
    if node.is_selfdestruct() {
        debank.call_create_type = "suicide".to_string();
    }
    if trace.steps.iter().any(|step| step.op.get() == SSTORE) {
        debank.self_storage_change = true;
        debank.storage_change = true;
    }
    debank
}

fn debank_event(node: &CallTraceNode, index: usize) -> DebankEvent {
    let log = &node.logs[index];
    let topics = log.raw_log.topics();
    DebankEvent {
        contract_id: log.address,
        selector: topics.first().map(|h| h.to_string()).unwrap_or_default(),
        topics: topics.iter().skip(1).map(|h| h.to_string()).collect(),
        data: log.raw_log.data.clone(),
        ..Default::default()
    }
}

fn build_node(
    tx_id: H256,
    parent_trace_id: String,
    pos_in_parent_trace: usize,
    node: &CallTraceNode,
    nodes: &[CallTraceNode],
) -> Node {
    let mut out = Node {
        trace: debank_trace(node),
        children: Vec::new(),
    };
    out.trace.parent_trace_id = parent_trace_id;
    out.trace.pos_in_parent_trace = pos_in_parent_trace;
    out.trace.tx_id = tx_id;
    out.trace.id = out.trace.debank_id();
    let id = out.trace.id.clone();
    for member in &node.ordering {
        match *member {
            TraceMemberOrder::Call(i) => {
                let child = &nodes[node.children[i]];
                // revm-inspectors leaves value-free precompile calls out of the
                // call tree; evm2-inspectors keeps them and only marks them.
                let precompile = child.trace.maybe_precompile == Some(true)
                    && child.trace.value.is_zero();
                if !child.trace.success || precompile {
                    continue;
                }
                let child = build_node(tx_id, id.clone(), out.children.len(), child, nodes);
                if child.trace.storage_change {
                    out.trace.storage_change = true;
                }
                out.children.push(TraceOrLog::Trace(child));
            }
            TraceMemberOrder::Log(i) => {
                let mut event = debank_event(node, i);
                event.pos_in_parent_trace = out.children.len();
                event.tx_id = tx_id;
                event.parent_trace_id = id.clone();
                event.id = event.debank_id();
                out.children.push(TraceOrLog::Log(event));
            }
            TraceMemberOrder::Step(_) => {}
        }
    }
    out
}

fn flatten(node: &mut Node, traces: &mut Vec<DebankTrace>, events: &mut Vec<DebankEvent>) {
    traces.push(node.trace.clone());
    let id = node.trace.id.clone();
    for child in &mut node.children {
        match child {
            TraceOrLog::Trace(trace) => {
                trace.trace.parent_trace_id = id.clone();
                flatten(trace, traces, events);
            }
            TraceOrLog::Log(event) => events.push(event.clone()),
        }
    }
}

/// DeBank traces and events, built like
/// [`crate::api_impl::utils::build_debank_traces`].
pub(crate) fn build_debank_traces(
    tx_id: H256,
    traces: CallTraceArena,
) -> (Vec<DebankTrace>, Vec<DebankEvent>) {
    let nodes = traces.into_nodes();
    if nodes.is_empty() {
        return (vec![], vec![]);
    }
    let mut top = build_node(tx_id, "".to_string(), 0, &nodes[0], &nodes);
    let mut traces = vec![];
    let mut events = vec![];
    flatten(&mut top, &mut traces, &mut events);
    (traces, events)
}
