use crate::api_impl::evm2::types::{ExecutionResult, HaltReason};
use alloy::sol_types::decode_revert_reason;
use evm2::interpreter::InstrStop;
use leafage_evm_types::{Log, PreError, PreErrorCode, PreResult};

impl From<HaltReason> for PreErrorCode {
    fn from(reason: HaltReason) -> Self {
        match reason.0 {
            InstrStop::OutOfFunds => PreErrorCode::InsufficientBalane,
            _ => PreErrorCode::UnKnown,
        }
    }
}

impl From<ExecutionResult> for PreResult {
    fn from(exec_res: ExecutionResult) -> Self {
        match exec_res {
            ExecutionResult::Revert { gas, output, .. } => {
                let reason = decode_revert_reason(&output).unwrap_or("execution revert".to_string());
                let pre_error = PreError {
                    msg: reason,
                    code: PreErrorCode::Reverted as i64,
                };
                let pre_res = PreResult {
                    error: pre_error,
                    gas_used: gas.tx_gas_used(),
                    ..Default::default()
                };
                pre_res
            }
            ExecutionResult::Halt { reason, gas, .. } => {
                let code = PreErrorCode::from(reason.clone()) as i64;
                let pre_error = PreError {
                    msg: format!("{:?}", reason),
                    code,
                };
                let pre_res = PreResult {
                    error: pre_error,
                    gas_used: gas.tx_gas_used(),
                    ..Default::default()
                };
                pre_res
            }
            ExecutionResult::Success { gas, logs, .. } => {
                let mut trace_logs = vec![];
                let mut log_index = 0;
                for log in logs {
                    trace_logs.push(Log {
                        inner: log,
                        log_index: Some(log_index),
                        removed: false,
                        ..Default::default()
                    });
                    log_index += 1;
                }
                let pre_res = PreResult {
                    gas_used: gas.tx_gas_used(),
                    logs: trace_logs,
                    ..Default::default()
                };
                pre_res
            }
        }
    }
}
