use crate::api_impl::evm2::types::{ExecutionResult, HaltReason};
use alloy::sol_types::decode_revert_reason;
use evm2::interpreter::opcode::OpCode;
use evm2::interpreter::InstrStop;
use evm2_inspectors::tracing::types::{CallKind, CallLog, CallTraceNode};
use leafage_evm_types::{
    Bytes, DebankErrorCode, DebankEvent, DebankSingleCallResult, DebankSingleSimulateResult,
    DebankTrace,
};

impl From<HaltReason> for DebankErrorCode {
    fn from(reason: HaltReason) -> Self {
        match reason.0 {
            InstrStop::OutOfFunds => DebankErrorCode::BalanceExhausted,
            InstrStop::NonceOverflow => DebankErrorCode::NonceError,
            stop if stop.is_out_of_gas() => DebankErrorCode::GasExhausted,
            _ => DebankErrorCode::EvmFailed,
        }
    }
}

impl From<ExecutionResult> for DebankSingleCallResult {
    fn from(exec_res: ExecutionResult) -> Self {
        let res = match exec_res {
            ExecutionResult::Success {
                output, gas, ..
            } => DebankSingleCallResult {
                code: 0,
                err: "".to_string(),
                from_cache: false,
                result: output.into_data().0.into(),
                gas_used: gas.tx_gas_used() as i64,
                time_cost: 0.0,
            },
            ExecutionResult::Revert {
                output, gas, ..
            } => DebankSingleCallResult {
                code: DebankErrorCode::EvmRevert as i32,
                err: decode_revert_reason(&output).unwrap_or("execution revert".to_string()),
                from_cache: false,
                // Custom errors carry no reason string, and EIP-3668 clients need the raw data.
                result: output,
                gas_used: gas.tx_gas_used() as i64,
                time_cost: 0.0,
            },
            ExecutionResult::Halt { reason, gas, .. } => DebankSingleCallResult {
                code: DebankErrorCode::from(reason.clone()) as i32,
                err: format!("Halted: {:?}", reason),
                from_cache: false,
                result: Bytes::default(),
                gas_used: gas.tx_gas_used() as i64,
                time_cost: 0.0,
            },
        };
        res
    }
}

impl From<ExecutionResult> for DebankSingleSimulateResult {
    fn from(exec_res: ExecutionResult) -> Self {
        match exec_res {
            ExecutionResult::Revert { gas, output, .. } => {
                let reason =
                    decode_revert_reason(&output).unwrap_or("execution revert".to_string());
                let pre_res = DebankSingleSimulateResult {
                    code: DebankErrorCode::EvmRevert as i32,
                    err: reason,
                    gas_used: gas.tx_gas_used(),
                    ..Default::default()
                };
                pre_res
            }
            ExecutionResult::Halt { reason, gas, .. } => {
                let code = DebankErrorCode::from(reason.clone());
                let pre_res = DebankSingleSimulateResult {
                    code: code as i32,
                    err: format!("Halted: {:?}", reason),
                    gas_used: gas.tx_gas_used(),
                    ..Default::default()
                };
                pre_res
            }
            ExecutionResult::Success { gas, .. } => {
                let pre_res = DebankSingleSimulateResult {
                    gas_used: gas.tx_gas_used(),
                    ..Default::default()
                };
                pre_res
            }
        }
    }
}

/// `From` for the conversions whose types both come from other crates.
pub(crate) trait FromEvm2<T> {
    fn from(value: T) -> Self;
}

impl FromEvm2<&CallTraceNode> for DebankTrace {
    fn from(call_trace: &CallTraceNode) -> Self {
        let trace = &call_trace.trace;
        let mut debank_trace = DebankTrace {
            id: "".to_string(),
            from_addr: trace.caller,
            gas_limit: trace.gas_limit,
            input: trace.data.clone(),
            to_addr: trace.address,
            value: trace.value,
            gas_used: trace.gas_used,
            output: trace.output.clone(),
            call_create_type: match trace.kind {
                CallKind::Call
                | CallKind::StaticCall
                | CallKind::CallCode
                | CallKind::DelegateCall
                | CallKind::AuthCall => "call".to_string(),
                CallKind::Create | CallKind::Create2 => "create".to_string(),
            },
            call_type: match trace.kind {
                CallKind::Call
                | CallKind::StaticCall
                | CallKind::CallCode
                | CallKind::DelegateCall
                | CallKind::AuthCall => trace.kind.to_string(),
                _ => "".to_string(),
            },
            ..Default::default()
        };
        if call_trace.is_selfdestruct() {
            debank_trace.call_create_type = "suicide".to_string();
        }
        for op in trace.steps.iter() {
            if op.op == OpCode::SSTORE {
                debank_trace.self_storage_change = true;
                debank_trace.storage_change = true;
            }
        }
        debank_trace
    }
}

impl FromEvm2<&CallLog> for DebankEvent {
    fn from(log: &CallLog) -> Self {
        let selector = log
            .raw_log
            .topics()
            .first()
            .map(|h| h.to_string())
            .unwrap_or_default();
        let topics = if log.raw_log.topics().len() > 1 {
            log.raw_log.topics()[1..]
                .iter()
                .map(|h| h.to_string())
                .collect()
        } else {
            vec![]
        };

        DebankEvent {
            contract_id: log.address,
            selector,
            topics,
            data: log.raw_log.data.clone(),
            ..Default::default()
        }
    }
}
