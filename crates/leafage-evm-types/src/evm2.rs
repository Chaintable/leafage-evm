//! How the RPC reports an evm2 transaction result that halted: the error
//! codes and the halt text, as the revm path reports them.

use crate::{DebankErrorCode, PreErrorCode};
use evm2::interpreter::InstrStop;
use evm2::TxResultExt;
use std::borrow::Cow;

/// Read from a chain's transaction result extension for the RPC report of
/// a halt; called only for results that halted (`is_halt`). The defaults use
/// the stop. A chain whose extension records a halt of its own overrides
/// them, and a chain whose revm path printed every halt wrapped (`Base(..)`)
/// overrides `halt_text` for all halts, wrapping [`halt_text`].
pub trait RpcHalt: Sized {
    fn debank_code(result: &TxResultExt<Self>) -> DebankErrorCode {
        result.stop.into()
    }

    fn pre_code(result: &TxResultExt<Self>) -> PreErrorCode {
        result.stop.into()
    }

    /// The halt as the revm path prints it.
    fn halt_text(result: &TxResultExt<Self>) -> String {
        halt_text(result.stop).into_owned()
    }
}

impl RpcHalt for () {}

/// The halt as the revm path prints it (`{:?}` of its `HaltReason`); a stop
/// that is not a halt prints as the evm2 stop.
pub fn halt_text(stop: InstrStop) -> Cow<'static, str> {
    use InstrStop as S;
    Cow::Borrowed(match stop {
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
        _ => return Cow::Owned(format!("{stop:?}")),
    })
}

#[cfg(test)]
mod tests {
    use super::{halt_text, RpcHalt};
    use crate::{
        DebankErrorCode, DebankEvent, DebankSingleCallResult, DebankSingleSimulateResult,
        DebankTrace, PreErrorCode, PreResult, SingleCallResult,
    };
    use alloy::primitives::{address, Address, Bytes, Log, LogData, B256, U256};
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

    fn json(v: impl serde::Serialize) -> serde_json::Value {
        serde_json::to_value(v).unwrap()
    }

    /// Every RPC conversion of the evm2 result gives the JSON of the
    /// corresponding revm result.
    fn assert_same_rpc<E, H>(evm2: TxResultExt<E>, revm: ExecutionResult<H>)
    where
        E: RpcHalt + Clone,
        H: Clone + std::fmt::Debug,
        DebankErrorCode: From<H>,
        PreErrorCode: From<H>,
    {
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
                ExecutionResult::<HaltReason>::Success {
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
            ExecutionResult::<HaltReason>::Success {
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
            ExecutionResult::<HaltReason>::Revert {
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
                ExecutionResult::<HaltReason>::Success {
                    reason,
                    gas,
                    logs: vec![],
                    output,
                },
            );
        }
    }

    /// A chain extension like OP's: a failed deposit is a halt of its own,
    /// and the revm path printed every other halt wrapped as `Base(..)`.
    #[derive(Clone, Debug, Default)]
    struct OpLikeExt {
        failed_deposit: bool,
    }

    impl RpcHalt for OpLikeExt {
        fn debank_code(result: &TxResultExt<Self>) -> DebankErrorCode {
            match result.ext.failed_deposit {
                true => DebankErrorCode::EvmFailed,
                false => result.stop.into(),
            }
        }

        fn pre_code(result: &TxResultExt<Self>) -> PreErrorCode {
            match result.ext.failed_deposit {
                true => PreErrorCode::UnKnown,
                false => result.stop.into(),
            }
        }

        fn halt_text(result: &TxResultExt<Self>) -> String {
            match result.ext.failed_deposit {
                true => "FailedDeposit".to_string(),
                false => format!("Base({})", halt_text(result.stop)),
            }
        }
    }

    #[test]
    fn chain_halts_match_revm() {
        use op_revm::OpHaltReason;
        let cases = [
            (
                false,
                InstrStop::OutOfFunds,
                OpHaltReason::Base(HaltReason::OutOfFunds),
            ),
            (
                false,
                InstrStop::NonceOverflow,
                OpHaltReason::Base(HaltReason::NonceOverflow),
            ),
            (
                false,
                InstrStop::MemoryOOG,
                OpHaltReason::Base(HaltReason::OutOfGas(Oog::Memory)),
            ),
            (
                false,
                InstrStop::InvalidJump,
                OpHaltReason::Base(HaltReason::InvalidJump),
            ),
            (true, InstrStop::OutOfFunds, OpHaltReason::FailedDeposit),
        ];
        for (failed_deposit, stop, reason) in cases {
            let result = tx_result(false, stop).with_ext(OpLikeExt { failed_deposit });
            let gas = revm_gas(&result.clone().with_ext(()));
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
    fn block_env_matches_revm() {
        use crate::{block_env_from_block, block_env_from_block_evm2, Block, H256};
        for (difficulty, base_fee, excess_blob_gas, slot) in [
            (U256::ZERO, Some(7), Some(0x100_0000), Some(16_179_200)),
            (U256::from(9), None, None, None),
        ] {
            let mut block = Block::<H256>::default();
            let header = &mut block.header.inner;
            header.number = 100;
            header.beneficiary = CREATED;
            header.timestamp = 1_700_000_000;
            header.difficulty = difficulty;
            header.base_fee_per_gas = base_fee;
            header.gas_limit = 30_000_000;
            header.mix_hash = B256::with_last_byte(0xab);
            header.excess_blob_gas = excess_blob_gas;
            header.slot_number = slot;

            let revm = block_env_from_block(&block);
            let evm2 = block_env_from_block_evm2(&block);
            assert_eq!(evm2.number, revm.number);
            assert_eq!(evm2.beneficiary, revm.beneficiary);
            assert_eq!(evm2.timestamp, revm.timestamp);
            assert_eq!(evm2.difficulty, revm.difficulty);
            assert_eq!(evm2.basefee, U256::from(revm.basefee));
            assert_eq!(evm2.gas_limit, U256::from(revm.gas_limit));
            assert_eq!(
                evm2.prevrandao,
                U256::from_be_bytes(revm.prevrandao.unwrap().0)
            );
            assert_eq!(
                evm2.blob_basefee,
                U256::from(revm.blob_excess_gas_and_price.unwrap().blob_gasprice)
            );
            assert_eq!(revm.slot_num, slot.unwrap_or_default());
            assert_eq!(evm2.slot_num, U256::from(revm.slot_num));
        }
    }

    fn revm_step(op: u8) -> revm_inspectors::tracing::types::CallTraceStep {
        revm_inspectors::tracing::types::CallTraceStep {
            pc: 0,
            op: revm_bytecode::opcode::OpCode::new(op).unwrap(),
            stack: None,
            push_stack: None,
            memory: None,
            returndata: Bytes::new(),
            gas_remaining: 0,
            gas_refund_counter: 0,
            gas_used: 0,
            gas_cost: 0,
            state_gas_cost: None,
            state_gas_reservoir: None,
            state_gas_spent: 0,
            storage_change: None,
            status: None,
            immediate_bytes: None,
            decoded: None,
        }
    }

    fn evm2_step(op: u8) -> evm2_inspectors::tracing::types::CallTraceStep {
        evm2_inspectors::tracing::types::CallTraceStep {
            pc: 0,
            op: evm2::interpreter::opcode::OpCode::new(op).unwrap(),
            op_naming: evm2_inspectors::tracing::types::OpNaming::Table,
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

    #[test]
    fn trace_and_event_match_revm() {
        use evm2_inspectors::tracing::types as e2;
        use revm_inspectors::tracing::types as rv;
        const SSTORE: u8 = 0x55;
        const ADD: u8 = 0x01;
        let kinds = [
            (rv::CallKind::Call, e2::CallKind::Call),
            (rv::CallKind::StaticCall, e2::CallKind::StaticCall),
            (rv::CallKind::CallCode, e2::CallKind::CallCode),
            (rv::CallKind::DelegateCall, e2::CallKind::DelegateCall),
            (rv::CallKind::AuthCall, e2::CallKind::AuthCall),
            (rv::CallKind::Create, e2::CallKind::Create),
            (rv::CallKind::Create2, e2::CallKind::Create2),
        ];
        // (step op, selfdestruct by status, selfdestruct by refund target)
        let shapes = [
            (ADD, false, false),
            (SSTORE, false, false),
            (ADD, true, false),
            (ADD, false, true),
        ];
        for (rv_kind, e2_kind) in kinds {
            for (op, by_status, by_target) in shapes {
                let target = by_target.then_some(CREATED);
                let revm = rv::CallTraceNode {
                    trace: rv::CallTrace {
                        caller: CREATED,
                        address: Address::with_last_byte(2),
                        kind: rv_kind,
                        value: U256::from(3),
                        data: Bytes::from_static(&[1, 2]),
                        output: Bytes::from_static(&[3]),
                        gas_used: 21_000,
                        gas_limit: 50_000,
                        status: by_status
                            .then_some(revm::interpreter::InstructionResult::SelfDestruct),
                        selfdestruct_refund_target: target,
                        steps: vec![revm_step(op)],
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let evm2 = e2::CallTraceNode {
                    trace: e2::CallTrace {
                        caller: CREATED,
                        address: Address::with_last_byte(2),
                        kind: e2_kind,
                        value: U256::from(3),
                        data: Bytes::from_static(&[1, 2]),
                        output: Bytes::from_static(&[3]),
                        gas_used: 21_000,
                        gas_limit: 50_000,
                        status: by_status.then_some(InstrStop::SelfDestruct),
                        selfdestruct: target.map(|refund_target| {
                            Box::new(e2::SelfdestructTrace {
                                refund_target: Some(refund_target),
                                ..Default::default()
                            })
                        }),
                        steps: vec![evm2_step(op)],
                        ..Default::default()
                    },
                    ..Default::default()
                };
                assert_eq!(
                    json(DebankTrace::from(&evm2)),
                    json(DebankTrace::from(&revm)),
                    "{rv_kind:?} op {op:#x} {by_status} {by_target}"
                );
            }
        }

        for topics in [0, 1, 3] {
            let raw_log = LogData::new_unchecked(
                (0..topics).map(B256::with_last_byte).collect(),
                Bytes::from_static(&[9]),
            );
            let revm = rv::CallLog {
                address: CREATED,
                raw_log: raw_log.clone(),
                ..Default::default()
            };
            let evm2 = e2::CallLog {
                address: CREATED,
                raw_log,
                ..Default::default()
            };
            assert_eq!(
                json(DebankEvent::from(&evm2)),
                json(DebankEvent::from(&revm))
            );
        }
    }
}
