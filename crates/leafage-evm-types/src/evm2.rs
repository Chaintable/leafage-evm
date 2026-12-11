//! How the RPC reports an evm2 transaction result that halted: the error
//! codes and the halt text, as the revm path reports them.

use crate::{DebankErrorCode, PreErrorCode};
use evm2::interpreter::InstrStop;
use evm2::TxResultExt;

/// Read from a chain's transaction result extension for the RPC report of
/// a halt. The defaults use the stop; a chain whose extension records a
/// halt of its own overrides them.
pub trait RpcHalt: Sized {
    fn debank_code(result: &TxResultExt<Self>) -> DebankErrorCode {
        result.stop.into()
    }

    fn pre_code(result: &TxResultExt<Self>) -> PreErrorCode {
        result.stop.into()
    }

    /// The halt as the revm path prints it.
    fn halt_text(result: &TxResultExt<Self>) -> String {
        match halt_text(result.stop) {
            Some(text) => text.to_string(),
            None => format!("{:?}", result.stop),
        }
    }
}

impl RpcHalt for () {}

/// The halt as the revm path prints it (`{:?}` of its `HaltReason`);
/// `None` for stops that are not halts.
pub fn halt_text(stop: InstrStop) -> Option<&'static str> {
    use InstrStop as S;
    Some(match stop {
        S::OutOfGas => "OutOfGas(Basic)",
        S::MemoryOOG => "OutOfGas(Memory)",
        S::MemoryLimitOOG => "OutOfGas(MemoryLimit)",
        S::PrecompileOOG => "OutOfGas(Precompile)",
        S::InvalidOperandOOG => "OutOfGas(InvalidOperand)",
        S::ReentrancySentryOOG => "OutOfGas(ReentrancySentry)",
        S::OpcodeNotFound | S::InvalidImmediateEncoding => "OpcodeNotFound",
        S::InvalidFEOpcode => "InvalidFEOpcode",
        S::InvalidJump => "InvalidJump",
        S::NotActivated => "NotActivated",
        S::StackUnderflow => "StackUnderflow",
        S::StackOverflow => "StackOverflow",
        S::OutOfOffset => "OutOfOffset",
        S::CreateCollision => "CreateCollision",
        S::PrecompileError => "PrecompileError",
        S::NonceOverflow => "NonceOverflow",
        S::CreateContractSizeLimit => "CreateContractSizeLimit",
        S::CreateContractStartingWithEF => "CreateContractStartingWithEF",
        S::CreateInitCodeSizeLimit => "CreateInitCodeSizeLimit",
        S::StateChangeDuringStaticCall => "StateChangeDuringStaticCall",
        S::CallNotAllowedInsideStatic => "CallNotAllowedInsideStatic",
        S::OutOfFunds => "OutOfFunds",
        S::CallTooDeep => "CallTooDeep",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use crate::{DebankSingleCallResult, DebankSingleSimulateResult, PreResult, SingleCallResult};
    use alloy::primitives::{address, Address, Bytes, Log, LogData, B256};
    use evm2::interpreter::InstrStop;
    use evm2::TxResultExt;
    use revm::context::result::{
        ExecutionResult, HaltReason, OutOfGasError as Oog, Output, ResultGas, SuccessReason,
    };

    const CREATED: Address = address!("00000000000000000000000000000000000000c1");

    fn tx_result(status: bool, stop: InstrStop) -> TxResultExt {
        TxResultExt {
            status,
            stop,
            total_gas_spent: 50_000,
            refunded: 4_000,
            floor_gas: 21_000,
            output: Bytes::from_static(&[0x55, 0x6f, 0x18, 0x30, 0xde, 0xad]),
            logs: vec![Log {
                address: CREATED,
                data: LogData::new_unchecked(
                    vec![B256::with_last_byte(1)],
                    Bytes::from_static(&[7]),
                ),
            }],
            ..Default::default()
        }
    }

    fn revm_gas(result: &TxResultExt) -> ResultGas {
        ResultGas::new_with_state_gas(
            result.total_gas_spent,
            result.refunded,
            result.floor_gas,
            result.state_gas_spent,
        )
    }

    /// Every RPC conversion of the evm2 result gives the JSON of the revm
    /// result of the same execution.
    fn assert_same_rpc(evm2: TxResultExt, revm: ExecutionResult) {
        fn json(v: impl serde::Serialize) -> serde_json::Value {
            serde_json::to_value(v).unwrap()
        }
        assert_eq!(
            json(DebankSingleCallResult::from(evm2.clone())),
            json(DebankSingleCallResult::from(revm.clone())),
        );
        assert_eq!(
            json(DebankSingleSimulateResult::from(evm2.clone())),
            json(DebankSingleSimulateResult::from(revm.clone())),
        );
        assert_eq!(
            json(SingleCallResult::from(evm2.clone())),
            json(SingleCallResult::from(revm.clone())),
        );
        assert_eq!(json(PreResult::from(evm2)), json(PreResult::from(revm)));
    }

    #[test]
    fn halts_match_revm() {
        use InstrStop as S;
        let cases = [
            (S::OutOfGas, HaltReason::OutOfGas(Oog::Basic)),
            (S::MemoryOOG, HaltReason::OutOfGas(Oog::Memory)),
            (S::MemoryLimitOOG, HaltReason::OutOfGas(Oog::MemoryLimit)),
            (S::PrecompileOOG, HaltReason::OutOfGas(Oog::Precompile)),
            (
                S::InvalidOperandOOG,
                HaltReason::OutOfGas(Oog::InvalidOperand),
            ),
            (
                S::ReentrancySentryOOG,
                HaltReason::OutOfGas(Oog::ReentrancySentry),
            ),
            (S::OpcodeNotFound, HaltReason::OpcodeNotFound),
            (S::InvalidImmediateEncoding, HaltReason::OpcodeNotFound),
            (S::InvalidFEOpcode, HaltReason::InvalidFEOpcode),
            (S::InvalidJump, HaltReason::InvalidJump),
            (S::NotActivated, HaltReason::NotActivated),
            (S::StackUnderflow, HaltReason::StackUnderflow),
            (S::StackOverflow, HaltReason::StackOverflow),
            (S::OutOfOffset, HaltReason::OutOfOffset),
            (S::CreateCollision, HaltReason::CreateCollision),
            (S::PrecompileError, HaltReason::PrecompileError),
            (S::NonceOverflow, HaltReason::NonceOverflow),
            (
                S::CreateContractSizeLimit,
                HaltReason::CreateContractSizeLimit,
            ),
            (
                S::CreateContractStartingWithEF,
                HaltReason::CreateContractStartingWithEF,
            ),
            (
                S::CreateInitCodeSizeLimit,
                HaltReason::CreateInitCodeSizeLimit,
            ),
            (
                S::StateChangeDuringStaticCall,
                HaltReason::StateChangeDuringStaticCall,
            ),
            (
                S::CallNotAllowedInsideStatic,
                HaltReason::CallNotAllowedInsideStatic,
            ),
            (S::OutOfFunds, HaltReason::OutOfFunds),
            (S::CallTooDeep, HaltReason::CallTooDeep),
        ];
        for (stop, reason) in cases {
            let result = tx_result(false, stop);
            let gas = revm_gas(&result);
            assert!(result.is_halt(), "{stop:?}");
            assert_same_rpc(
                result,
                ExecutionResult::Halt {
                    reason,
                    gas,
                    logs: vec![],
                },
            );
        }
    }

    #[test]
    fn success_revert_and_create_match_revm() {
        for (stop, reason) in [
            (InstrStop::Stop, SuccessReason::Stop),
            (InstrStop::Return, SuccessReason::Return),
            (InstrStop::SelfDestruct, SuccessReason::SelfDestruct),
        ] {
            let result = tx_result(true, stop);
            let (gas, logs, output) = (
                revm_gas(&result),
                result.logs.clone(),
                result.output.clone(),
            );
            let output = Output::Call(output);
            assert_same_rpc(
                result,
                ExecutionResult::Success {
                    reason,
                    gas,
                    logs,
                    output,
                },
            );
        }

        let mut result = tx_result(true, InstrStop::Return);
        result.created_address = Some(CREATED);
        let (gas, logs) = (revm_gas(&result), result.logs.clone());
        let output = Output::Create(result.output.clone(), Some(CREATED));
        let reason = SuccessReason::Return;
        assert_same_rpc(
            result,
            ExecutionResult::Success {
                reason,
                gas,
                logs,
                output,
            },
        );

        let result = tx_result(false, InstrStop::Revert);
        let (gas, output) = (revm_gas(&result), result.output.clone());
        assert_same_rpc(
            result,
            ExecutionResult::Revert {
                gas,
                logs: vec![],
                output,
            },
        );
    }

    /// The reported gas is revm's: the refund applies, or the floor binds.
    #[test]
    fn gas_matches_revm() {
        for (total, refunded, floor) in [(50_000, 4_000, 21_000), (30_000, 6_000, 28_000)] {
            let result = TxResultExt {
                status: true,
                stop: InstrStop::Return,
                total_gas_spent: total,
                refunded,
                floor_gas: floor,
                ..Default::default()
            };
            let gas = revm_gas(&result);
            let output = Output::Call(Bytes::new());
            let reason = SuccessReason::Return;
            assert_same_rpc(
                result,
                ExecutionResult::Success {
                    reason,
                    gas,
                    logs: vec![],
                    output,
                },
            );
        }
    }
}
