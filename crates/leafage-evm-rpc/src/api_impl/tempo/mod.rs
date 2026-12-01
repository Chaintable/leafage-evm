pub(crate) mod api;
pub(super) mod events;

use alloy::primitives::Address;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::tempo::commitment;
use leafage_evm_storage::{tempo_projection, BlockContext, StateDB};
use leafage_evm_types::CallRequest;

pub(super) fn scope<S>(chain_id: u64, state: &S) -> Option<commitment::Scope>
where
    S: StateDB + BlockContext<Error = <S as StateDB>::Error> + Clone + 'static,
{
    if !matches!(chain_id, 4217 | 42431) {
        return None;
    }
    let state = state.clone();
    Some(commitment::enter(move |account| {
        tempo_projection::config_commitment(&state, chain_id, account).map_err(|e| e.to_string())
    }))
}

pub(super) fn check_addresses(
    chain_id: u64,
    addresses: impl IntoIterator<Item = Address>,
) -> RpcResult<()> {
    if matches!(chain_id, 4217 | 42431) {
        for address in addresses {
            tempo_projection::check_public_address(chain_id, address)
                .map_err(|e| crate::error::database_rpc_err(e.to_string()))?;
        }
    }
    Ok(())
}

pub(super) fn check_request(chain_id: u64, req: &CallRequest) -> RpcResult<()> {
    let access_list = req
        .access_list
        .iter()
        .flat_map(|list| list.iter().map(|item| item.address));
    check_addresses(
        chain_id,
        req.from
            .into_iter()
            .chain(req.to.and_then(|kind| kind.to().copied()))
            .chain(access_list),
    )
}

/// A sponsored estimate can precede selection of its payer. The writer reserves
/// a cold account access and estimates the rest as a transaction with no payer.
pub(super) fn reserve_sponsor_access(chain_id: u64, timestamp: u64, req: &mut CallRequest) -> u64 {
    use alloy::primitives::{Signature, U256};
    use leafage_evm_chains::tempo::hardfork::TempoHardfork;

    if !matches!(chain_id, 4217 | 42431) || !TempoHardfork::for_chain(chain_id, timestamp).is_t14()
    {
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
