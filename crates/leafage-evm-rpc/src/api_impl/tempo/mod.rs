pub(crate) mod api;
pub(super) mod events;

use alloy::primitives::Address;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::tempo::commitment;
use leafage_evm_storage::tempo_projection;
use leafage_evm_types::{CallRequest, DebankErrorCode, DebankSingleSimulateResult, H256};
use revm::context::result::ExecutionResult;
use revm_inspectors::tracing::CallTraceArena;

pub(crate) type Reader<S> = fn(&S, u64, Address) -> anyhow::Result<H256>;

/// Present only on a Tempo L1 RPC implementation with a known projection format.
#[derive(Debug, Clone)]
pub(crate) struct Projection<S> {
    read: Reader<S>,
    chain_id: u64,
}

impl<S: Clone + 'static> Projection<S> {
    pub(super) fn for_chain(chain_id: u64, read: Reader<S>) -> Option<Self> {
        tempo_projection::activation(chain_id).map(|_| Self { chain_id, read })
    }

    pub(super) fn call_scope(
        &self,
        state: &S,
        requests: &[CallRequest],
    ) -> RpcResult<commitment::Scope> {
        self.check_addresses(requests.iter().flat_map(request_addresses))?;
        Ok(self.scope(state))
    }

    pub(super) fn scope(&self, state: &S) -> commitment::Scope {
        let state = state.clone();
        let chain_id = self.chain_id;
        let read = self.read;
        commitment::enter(move |account| read(&state, chain_id, account).map_err(|e| e.to_string()))
    }

    pub(super) fn is_t14(&self, timestamp: u64) -> bool {
        leafage_evm_chains::tempo::hardfork::TempoHardfork::for_chain(self.chain_id, timestamp)
            .is_t14()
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
            tempo_projection::check_public_address(self.chain_id, address)
                .map_err(|e| crate::error::database_rpc_err(e.to_string()))?;
        }
        Ok(())
    }

    pub(super) fn check_multicall_requests(&self, requests: &[CallRequest]) -> RpcResult<()> {
        self.check_addresses(requests.iter().flat_map(multicall_addresses))
    }

    pub(super) fn public_block(&self, block: &mut serde_json::Value) {
        if let Some(fields) = block.as_object_mut() {
            fields.remove(tempo_projection::COVERAGE_FIELD);
        }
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

/// A plain state can prove an empty commitment only before the fork.
pub(super) fn uncovered_commitment<S: leafage_evm_storage::BlockContext>(
    state: &S,
    chain_id: u64,
    _account: Address,
) -> anyhow::Result<H256> {
    let block = state.block_info_arc()?;
    if tempo_projection::activation(chain_id).is_some_and(|fork| block.header.timestamp < fork) {
        return Ok(H256::ZERO);
    }
    anyhow::bail!(
        "TEMPO_PROJECTION_DATA_UNAVAILABLE: block {} {}",
        block.header.number,
        block.header.hash
    )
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
