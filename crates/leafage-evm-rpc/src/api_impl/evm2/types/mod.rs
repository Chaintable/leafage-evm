//! evm2 results in the shapes of revm's result types, so the conversions
//! and handlers copied from the revm path keep their code.

pub(crate) mod rpc;

use evm2::interpreter::InstrStop;
use evm2::registry::HandlerError;
use evm2::TxResultExt;
use leafage_evm_types::Bytes;

/// How a transaction that ran ended, like revm's `ExecutionResult`.
#[derive(Clone, Debug)]
pub(crate) enum ExecutionResult {
    Success {
        reason: SuccessReason,
        gas: ResultGas,
        logs: Vec<alloy::primitives::Log>,
        output: Output,
    },
    Revert {
        gas: ResultGas,
        logs: Vec<alloy::primitives::Log>,
        output: Bytes,
    },
    Halt {
        reason: HaltReason,
        gas: ResultGas,
        logs: Vec<alloy::primitives::Log>,
    },
}

/// How a successful transaction ended, like revm's `SuccessReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SuccessReason {
    Stop,
    Return,
    SelfDestruct,
}

impl ExecutionResult {
    pub(crate) fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }

    pub(crate) fn tx_gas_used(&self) -> u64 {
        match self {
            Self::Success { gas, .. } | Self::Revert { gas, .. } | Self::Halt { gas, .. } => {
                gas.tx_gas_used()
            }
        }
    }
}

impl<E> TryFrom<TxResultExt<E>> for ExecutionResult {
    type Error = HandlerError;

    fn try_from(result: TxResultExt<E>) -> Result<Self, HandlerError> {
        let gas = ResultGas {
            tx_gas_used: result.tx_gas_used(),
            refunded: result.refunded,
        };
        if result.is_success() {
            let reason = match result.stop {
                InstrStop::Stop => SuccessReason::Stop,
                InstrStop::SelfDestruct => SuccessReason::SelfDestruct,
                _ => SuccessReason::Return,
            };
            return Ok(ExecutionResult::Success {
                reason,
                gas,
                logs: result.logs,
                output: Output::Call(result.output),
            });
        }
        if result.is_revert() {
            return Ok(ExecutionResult::Revert {
                gas,
                logs: result.logs,
                output: result.output,
            });
        }
        if halt_text(result.stop).is_none() {
            return Err(HandlerError::Fatal(
                format!("unexpected stop: {:?}", result.stop).into(),
            ));
        }
        Ok(ExecutionResult::Halt {
            reason: HaltReason(result.stop),
            gas,
            logs: result.logs,
        })
    }
}

/// Gas of a transaction that ran, like revm's `ResultGas`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ResultGas {
    tx_gas_used: u64,
    refunded: u64,
}

impl ResultGas {
    pub(crate) fn tx_gas_used(&self) -> u64 {
        self.tx_gas_used
    }

    pub(crate) fn inner_refunded(&self) -> u64 {
        self.refunded
    }

    pub(crate) fn with_total_gas_spent(mut self, gas: u64) -> Self {
        self.tx_gas_used = gas;
        self
    }
}

/// Output of a successful transaction, like revm's `Output`.
#[derive(Clone, Debug)]
pub(crate) enum Output {
    Call(Bytes),
}

impl Output {
    pub(crate) fn data(&self) -> &Bytes {
        match self {
            Output::Call(data) => data,
        }
    }

    pub(crate) fn into_data(self) -> Bytes {
        match self {
            Output::Call(data) => data,
        }
    }
}

/// A halt, printed (`{:?}`) as revm prints its `HaltReason`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct HaltReason(pub InstrStop);

impl std::fmt::Debug for HaltReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(halt_text(self.0).unwrap_or_default())
    }
}

/// The halt as the revm path prints it (`{:?}` of its `HaltReason`);
/// `None` for stops that are not halts.
pub(crate) fn halt_text(stop: InstrStop) -> Option<&'static str> {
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
