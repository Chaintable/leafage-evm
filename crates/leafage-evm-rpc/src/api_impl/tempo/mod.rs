pub(crate) mod api;
pub(super) mod events;
mod projection;

use alloy::primitives::Address;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::tempo::commitment;
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead, StateDB};
use leafage_evm_types::{
    BlockInfo, CallRequest, DebankErrorCode, DebankSingleSimulateResult, H256,
};
use revm::context::result::ExecutionResult;
use revm_inspectors::tracing::CallTraceArena;
use std::{fmt, path::PathBuf, sync::Arc};

#[derive(Clone)]
pub(super) struct CommitmentReader(Arc<dyn Fn(Address) -> anyhow::Result<H256> + Send + Sync>);

impl CommitmentReader {
    pub(super) fn scope(&self) -> commitment::Scope {
        let read = self.0.clone();
        commitment::enter(move |account| read(account).map_err(|e| e.to_string()))
    }
}

type Pin<S> = Arc<dyn Fn(&S, &Arc<BlockInfo>) -> CommitmentReader + Send + Sync>;

#[derive(Clone)]
pub(crate) struct Projection<S> {
    pin: Pin<S>,
    chain_id: u64,
}

impl<S> fmt::Debug for Projection<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Projection")
            .field("chain_id", &self.chain_id)
            .finish_non_exhaustive()
    }
}

impl<S> Projection<S>
where
    S: BlockContext<Error = <S as StateDB>::Error> + StateDB + Send + Sync + Clone + 'static,
{
    pub(super) fn from_env<DB>(chain_id: u64, db: DB) -> Option<Self>
    where
        DB: EvmStorageRead<StateDB = S> + BlockIndex + Send + Sync + 'static,
    {
        let path = std::env::var_os("LEAFAGE_TEMPO_PROJECTION_MANIFEST").map(PathBuf::from);
        Self::new(chain_id, db, path)
    }

    fn new<DB>(chain_id: u64, db: DB, path: Option<PathBuf>) -> Option<Self>
    where
        DB: EvmStorageRead<StateDB = S> + BlockIndex + Send + Sync + 'static,
    {
        if !matches!(chain_id, 4217 | 42431) {
            return None;
        }
        let source = projection::Source::open(path, chain_id, db);
        Some(Self {
            chain_id,
            pin: Arc::new(move |state, block| {
                CommitmentReader(Arc::new(source.pin(state.clone(), block.clone())))
            }),
        })
    }
}

impl<S> Projection<S> {
    pub(super) fn pin(&self, state: &S, block: &Arc<BlockInfo>) -> CommitmentReader {
        (self.pin)(state, block)
    }

    pub(super) fn call_scope(
        &self,
        state: &S,
        block: &Arc<BlockInfo>,
        requests: &[CallRequest],
    ) -> RpcResult<commitment::Scope> {
        self.check_addresses(requests.iter().flat_map(request_addresses))?;
        Ok(self.scope(state, block))
    }

    pub(super) fn scope(&self, state: &S, block: &Arc<BlockInfo>) -> commitment::Scope {
        self.pin(state, block).scope()
    }

    pub(super) fn is_t14(&self, timestamp: u64) -> bool {
        TempoHardfork::for_chain(self.chain_id, timestamp).is_t14()
    }

    pub(super) fn simulation_result<H: std::fmt::Debug + Clone>(
        &self,
        tx_hash: H256,
        arena: CallTraceArena,
        execution: ExecutionResult<H>,
        next_log_index: &mut u32,
    ) -> DebankSingleSimulateResult
    where
        DebankErrorCode: From<H>,
    {
        let traces = events::from_receipt(
            tx_hash,
            arena,
            execution.is_success(),
            execution.logs(),
            next_log_index,
        );
        let mut result: DebankSingleSimulateResult = execution.into();
        result.traces = traces.traces;
        result.events = traces.events;
        result.error_traces = Some(traces.error_traces);
        result.error_events = Some(traces.error_events);
        result
    }
    pub(super) fn check_addresses(
        &self,
        addresses: impl IntoIterator<Item = Address>,
    ) -> RpcResult<()> {
        for address in addresses {
            projection::check_public_address(address)
                .map_err(|e| crate::error::database_rpc_err(e.to_string()))?;
        }
        Ok(())
    }

    pub(super) fn check_multicall_requests(&self, requests: &[CallRequest]) -> RpcResult<()> {
        self.check_addresses(requests.iter().flat_map(multicall_addresses))
    }

    /// A sponsored estimate can precede selection of its payer. The writer reserves
    /// a cold account access and estimates the rest as a transaction with no payer.
    pub(super) fn reserve_sponsor_access(&self, timestamp: u64, req: &mut CallRequest) -> u64 {
        use alloy::primitives::{Signature, U256};

        if !self.is_t14(timestamp) {
            return 0;
        }
        let marker = Signature::new(U256::ZERO, U256::ZERO, false);
        if req
            .other
            .get_deserialized::<Signature>("feePayerSignature")
            .and_then(Result::ok)
            != Some(marker)
        {
            return 0;
        }
        req.other.remove("feePayerSignature");
        const COLD_ACCOUNT_ACCESS: u64 = 2_600;
        req.gas = req.gas.map(|gas| gas.saturating_sub(COLD_ACCOUNT_ACCESS));
        COLD_ACCOUNT_ACCESS
    }
}

fn request_addresses(req: &CallRequest) -> impl Iterator<Item = Address> + '_ {
    let access_list = req
        .access_list
        .iter()
        .flat_map(|list| list.iter().map(|item| item.address));
    req.from
        .into_iter()
        .chain(req.to.and_then(|kind| kind.to().copied()))
        .chain(access_list)
}

fn multicall_addresses(req: &CallRequest) -> impl Iterator<Item = Address> + '_ {
    // The native-token shortcut also reads the ABI argument before executing the EVM.
    let native_balance = req
        .to
        .and_then(|kind| kind.to().copied())
        .filter(|to| *to == *super::utils::NATIVE_TOKEN_SENTINEL)
        .and_then(|_| req.input.input())
        .filter(|data| data.starts_with(&[0x70, 0xa0, 0x82, 0x31]))
        .and_then(|data| super::eth::balance_of_account(data));
    request_addresses(req).chain(native_balance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicall_guard_includes_native_balance_argument_only_when_decoded() {
        let sentinel = *super::super::utils::NATIVE_TOKEN_SENTINEL;
        let sender = Address::repeat_byte(0x11);
        let owner = Address::repeat_byte(0x77);
        let token = Address::repeat_byte(0x22);
        let mut data = vec![0x70, 0xa0, 0x82, 0x31];
        data.extend_from_slice(owner.into_word().as_slice());
        let mut other_selector = data.clone();
        other_selector[0] = 0x80;
        let mut trailing = data.clone();
        trailing.push(0xff);
        for (to, calldata, checked) in [
            (sentinel, data.as_slice(), true),
            (sentinel, trailing.as_slice(), true),
            (sentinel, &data[..35], false),
            (sentinel, &data[..3], false),
            (sentinel, other_selector.as_slice(), false),
            (token, data.as_slice(), false),
        ] {
            let req = serde_json::from_value(serde_json::json!({
                "from":sender, "to":to, "data":alloy::hex::encode_prefixed(calldata),
            }))
            .unwrap();
            let mut expected = vec![sender, to];
            if checked {
                expected.push(owner);
            }
            assert_eq!(multicall_addresses(&req).collect::<Vec<_>>(), expected);
        }
    }
}
