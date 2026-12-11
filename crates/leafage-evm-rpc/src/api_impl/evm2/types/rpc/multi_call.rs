use crate::api_impl::evm2::types::ExecutionResult;
use alloy::sol_types::decode_revert_reason;
use leafage_evm_types::{Bytes, MultiCallErrorCode, SingleCallResult};

impl From<ExecutionResult> for SingleCallResult {
    fn from(exec_res: ExecutionResult) -> Self {
        let res = match exec_res {
            ExecutionResult::Success {
                output, gas, ..
            } => SingleCallResult {
                code: MultiCallErrorCode::Success as i32,
                err: "".to_string(),
                from_cache: false,
                result: output.into_data().0.into(),
                gas_used: gas.tx_gas_used() as i64,
                time_cost: 0.0,
            },
            ExecutionResult::Revert {
                output, gas, ..
            } => SingleCallResult {
                code: MultiCallErrorCode::EVMReverted as i32,
                err: decode_revert_reason(&output).unwrap_or("execution revert".to_string()),
                from_cache: false,
                // Custom errors carry no reason string, and EIP-3668 clients need the raw data.
                result: output,
                gas_used: gas.tx_gas_used() as i64,
                time_cost: 0.0,
            },
            ExecutionResult::Halt { reason, gas, .. } => SingleCallResult {
                code: MultiCallErrorCode::EVMCancelled as i32,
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
