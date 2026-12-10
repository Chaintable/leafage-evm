//! The boundary between the shared RPC flows (`debank.rs`, `eth.rs`,
//! `pre.rs`) and the EVM. The flows handle requests, loops, cancellation,
//! parallel scheduling and the estimateGas search; an [`ExecEngine`] builds
//! request state, executes and converts results using only the types here.

use crate::api_impl::core::ApiBase;
use crate::error::rpc_error_with_code;
use alloy::primitives::{Address, Bytes, Log, U256};
use alloy::sol_types::decode_revert_reason;
use jsonrpsee::core::RpcResult;
use jsonrpsee::types::ErrorObjectOwned;
use leafage_evm_storage::EvmStorageRead;
use leafage_evm_types::{
    BlockInfo, BlockOverrides, CallRequest, DebankErrorCode, DebankEvent, DebankSingleCallResult,
    DebankSingleSimulateResult, DebankTrace, DefaultFrame, LocalizedTransactionTrace,
    MultiCallErrorCode, PreError, PreErrorCode, PreResult, SingleCallResult, StateOverride,
    TransactionInfo, H256,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The state type of an engine's storage.
pub(crate) type StateOf<E> = <<E as ApiBase>::DB as EvmStorageRead>::StateDB;

/// Runs one read-only call of a [`ExecEngine::with_calls`] run.
pub(crate) type CallRunner<'a> = dyn FnMut(CallRequest) -> Result<ExecOutcome, ExecError> + 'a;

/// How the calls of one [`ExecEngine::open_calls`] run read state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallCache {
    /// Straight from the block state, without overrides (`eth_multiCall`).
    Plain,
    /// Through the overrides, without caching reads (`eth_call`).
    Overlay,
    /// Through the overrides and a read cache shared by the calls
    /// (`contractMultiCall`).
    Request,
}

/// The trace a simulated transaction returns.
pub(crate) enum TraceRequest {
    /// DeBank traces and events of the transaction `tx_hash`.
    Debank { tx_hash: H256 },
    /// Parity traces localized to the transaction.
    Parity(TransactionInfo),
    /// Geth struct logs.
    Geth,
}

pub(crate) enum TraceOutput {
    Debank(Vec<DebankTrace>, Vec<DebankEvent>),
    Parity(Vec<LocalizedTransactionTrace>),
    Geth(DefaultFrame),
}

/// Result of one execution.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ExecOutcome {
    Success {
        /// Gas the sender pays.
        gas_used: u64,
        /// Refund before the EIP-3529 cap and the calldata floor.
        refunded: u64,
        output: Bytes,
        logs: Vec<Log>,
    },
    Revert {
        gas_used: u64,
        output: Bytes,
    },
    Halt {
        gas_used: u64,
        halt: HaltInfo,
    },
}

/// A halt, already converted to what each RPC reports for it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HaltInfo {
    /// `{:?}` of the chain's halt reason.
    pub reason: String,
    pub debank_code: i32,
    pub pre_code: i64,
    pub estimate: EstimateHalt,
}

/// What the estimateGas search does after a halt.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum EstimateHalt {
    /// Out of gas: try a higher limit.
    RaiseLow,
    /// Give up with this error.
    Fail { code: i32, message: String },
}

/// An execution that did not produce a result.
#[derive(Debug)]
pub(crate) struct ExecError {
    pub rpc: ErrorObjectOwned,
    /// Only this call failed; a multicall keeps its other results.
    pub call_scoped: bool,
    /// How the estimateGas search treats it; `None` returns `rpc`.
    pub estimate: Option<EstimateTxError>,
}

impl ExecError {
    /// An error that fails the whole request.
    pub(crate) fn request(rpc: ErrorObjectOwned) -> Self {
        Self {
            rpc,
            call_scoped: false,
            estimate: None,
        }
    }
}

/// A rejected transaction as the estimateGas search sees it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum EstimateTxError {
    /// The gas limit is above a cap: try a lower limit.
    LowerHigh,
    /// The gas limit is below the intrinsic or floor cost: try a higher limit.
    RaiseLow,
    /// Give up; `{:?}` of the rejection.
    Invalid(String),
}

/// One estimateGas request: a transaction built from the request, which the
/// shared search executes at different gas limits.
pub(crate) trait Estimator {
    /// The transaction's gas limit before the search changes it.
    fn gas_limit(&self) -> u64;
    /// The highest gas limit the chain accepts for the block.
    fn max_gas_limit(&self) -> u64;
    /// A call without input to an account without code, which needs only
    /// the base cost.
    fn is_transfer_to_no_code(&mut self) -> bool;
    /// The gas the sender can pay for, when the transaction has a gas price.
    fn gas_allowance(&mut self) -> RpcResult<Option<u64>>;
    /// Executes the transaction with `gas_limit`.
    fn run(&mut self, gas_limit: u64) -> Result<ExecOutcome, ExecError>;
    /// Gas charged outside execution, such as an L1 data fee.
    fn l1_overhead(&mut self, gas_limit: u64) -> u64;
}

pub(crate) trait ExecEngine: ApiBase
where
    Self::DB: EvmStorageRead,
{
    /// Request state for a run of independent read-only calls. Parallel
    /// multicall clones one per worker.
    type CallState: Clone + Send + 'static;
    /// Request state for transactions that commit, one after another.
    type SimState;

    /// The balance every account reports, on chains without a native token.
    fn virtual_balance(&self) -> Option<U256>;

    /// Prepares `state` with the overrides. `prefetch` warms the accounts
    /// those calls touch where the storage supports batched reads.
    fn open_calls(
        &self,
        state: StateOf<Self>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
        state_override: Option<StateOverride>,
        cache: CallCache,
        prefetch: Option<(&[CallRequest], &CancellationToken)>,
    ) -> RpcResult<Self::CallState>;

    /// Runs `f` with a runner for calls that never see each other's state
    /// changes. The engine may reuse one EVM for the whole run, so the
    /// runner must not be called again after a call panicked.
    fn with_calls<R>(&self, calls: Self::CallState, f: impl FnOnce(&mut CallRunner<'_>) -> R) -> R;

    /// Prepares `state` with the block overrides, including the system
    /// changes a block with a new number makes before its transactions.
    fn open_simulation(
        &self,
        state: StateOf<Self>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
    ) -> RpcResult<Self::SimState>;

    /// Executes `request` and commits it to `sim`. `replay_index` is the
    /// transaction's position in a batch, for chains whose replay
    /// protection depends on it.
    fn simulate(
        &self,
        sim: &mut Self::SimState,
        request: CallRequest,
        replay_index: Option<u64>,
        trace: TraceRequest,
    ) -> RpcResult<(ExecOutcome, TraceOutput)>;

    /// Simulates without the EVM, on chains that need it. Returns the
    /// results and whether all succeeded.
    fn simulate_natively(
        &self,
        _sim: &mut Self::SimState,
        _requests: &[CallRequest],
        _cancel_token: &CancellationToken,
    ) -> Option<RpcResult<(Vec<DebankSingleSimulateResult>, bool)>> {
        None
    }

    /// Runs `search` on an [`Estimator`] for `request`, or answers without
    /// it on chains that estimate natively.
    fn estimate(
        &self,
        state: StateOf<Self>,
        block: &Arc<BlockInfo>,
        block_overrides: Option<BlockOverrides>,
        request: CallRequest,
        cancel_token: CancellationToken,
        search: impl FnOnce(&mut dyn Estimator) -> RpcResult<U256>,
    ) -> RpcResult<U256>;
}

/// The `from` and `to` accounts of a multicall's calls that `cached` does
/// not have yet, deduplicated, for a batched read before the calls run.
/// Skips the native-token sentinel, whose calls bypass the EVM.
pub(crate) fn prefetch_addresses(
    requests: &[CallRequest],
    cached: impl Fn(&Address) -> bool,
) -> Vec<Address> {
    // leafage-py chunks multicalls at 20 calls, so real traffic
    // always fits this window; on oversized batches the tail keeps
    // lazy on-demand reads instead of growing the eager work done
    // ahead of the loop's fast_fail / cancellation checks.
    const MAX_PREFETCH_CALLS: usize = 32;
    let mut addresses: Vec<Address> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for request in requests.iter().take(MAX_PREFETCH_CALLS) {
        let to = request.to.and_then(|txkind| txkind.to().copied());
        for address in request.from.into_iter().chain(to) {
            if address == *crate::api_impl::utils::NATIVE_TOKEN_SENTINEL {
                continue;
            }
            if !cached(&address) && seen.insert(address) {
                addresses.push(address);
            }
        }
    }
    addresses
}

fn revert_reason(output: &Bytes) -> String {
    decode_revert_reason(output).unwrap_or("execution revert".to_string())
}

impl ExecOutcome {
    pub(crate) fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }

    pub(crate) fn gas_used(&self) -> u64 {
        match self {
            Self::Success { gas_used, .. }
            | Self::Revert { gas_used, .. }
            | Self::Halt { gas_used, .. } => *gas_used,
        }
    }

    pub(crate) fn into_debank_call(self) -> DebankSingleCallResult {
        match self {
            Self::Success {
                gas_used, output, ..
            } => DebankSingleCallResult {
                code: 0,
                err: "".to_string(),
                from_cache: false,
                result: output,
                gas_used: gas_used as i64,
                time_cost: 0.0,
            },
            Self::Revert { gas_used, output } => DebankSingleCallResult {
                code: DebankErrorCode::EvmRevert as i32,
                err: revert_reason(&output),
                from_cache: false,
                // Custom errors carry no reason string, and EIP-3668 clients need the raw data.
                result: output,
                gas_used: gas_used as i64,
                time_cost: 0.0,
            },
            Self::Halt { gas_used, halt } => DebankSingleCallResult {
                code: halt.debank_code,
                err: format!("Halted: {}", halt.reason),
                from_cache: false,
                result: Bytes::default(),
                gas_used: gas_used as i64,
                time_cost: 0.0,
            },
        }
    }

    pub(crate) fn into_multi_call(self) -> SingleCallResult {
        match self {
            Self::Success {
                gas_used, output, ..
            } => SingleCallResult {
                code: MultiCallErrorCode::Success as i32,
                err: "".to_string(),
                from_cache: false,
                result: output,
                gas_used: gas_used as i64,
                time_cost: 0.0,
            },
            Self::Revert { gas_used, output } => SingleCallResult {
                code: MultiCallErrorCode::EVMReverted as i32,
                err: revert_reason(&output),
                from_cache: false,
                // Custom errors carry no reason string, and EIP-3668 clients need the raw data.
                result: output,
                gas_used: gas_used as i64,
                time_cost: 0.0,
            },
            Self::Halt { gas_used, halt } => SingleCallResult {
                code: MultiCallErrorCode::EVMCancelled as i32,
                err: format!("Halted: {}", halt.reason),
                from_cache: false,
                result: Bytes::default(),
                gas_used: gas_used as i64,
                time_cost: 0.0,
            },
        }
    }

    pub(crate) fn into_debank_simulate(self) -> DebankSingleSimulateResult {
        match self {
            Self::Success { gas_used, .. } => DebankSingleSimulateResult {
                gas_used,
                ..Default::default()
            },
            Self::Revert { gas_used, output } => DebankSingleSimulateResult {
                code: DebankErrorCode::EvmRevert as i32,
                err: revert_reason(&output),
                gas_used,
                ..Default::default()
            },
            Self::Halt { gas_used, halt } => DebankSingleSimulateResult {
                code: halt.debank_code,
                err: format!("Halted: {}", halt.reason),
                gas_used,
                ..Default::default()
            },
        }
    }

    pub(crate) fn into_pre(self) -> PreResult {
        match self {
            Self::Success { gas_used, logs, .. } => PreResult {
                gas_used,
                logs: logs
                    .into_iter()
                    .enumerate()
                    .map(|(index, log)| leafage_evm_types::Log {
                        inner: log,
                        log_index: Some(index as u64),
                        removed: false,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            },
            Self::Revert { gas_used, output } => PreResult {
                error: PreError {
                    msg: revert_reason(&output),
                    code: PreErrorCode::Reverted as i64,
                },
                gas_used,
                ..Default::default()
            },
            Self::Halt { gas_used, halt } => PreResult {
                error: PreError {
                    msg: halt.reason,
                    code: halt.pre_code,
                },
                gas_used,
                ..Default::default()
            },
        }
    }

    /// The `eth_call` response.
    pub(crate) fn into_eth_call(self) -> RpcResult<Bytes> {
        match self {
            Self::Success { output, .. } => Ok(output),
            Self::Revert { output, .. } => Err(rpc_error_with_code(
                DebankErrorCode::EvmRevert as i32,
                format!("Reverted: {:?}", revert_reason(&output)),
            )),
            Self::Halt { gas_used, halt } => Err(rpc_error_with_code(
                halt.debank_code,
                format!("Halted: {} {}", halt.reason, gas_used),
            )),
        }
    }
}
