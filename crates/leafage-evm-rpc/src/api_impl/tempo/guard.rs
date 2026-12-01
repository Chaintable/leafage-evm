//! Validate public addresses before a virtual result, cache hit or upstream forwarding.
use super::{api::TempoApiImpl, multicall_addresses, projection, request_addresses};
use crate::api::{BlockxApiServer, DebankApiServer, EthApiServer, PreApiServer};
use crate::api_impl::core::Api;
use alloy::rpc::types::state::StateOverride;
use jsonrpsee::{core::RpcResult, proc_macros::rpc, RpcModule};
use leafage_evm_storage::{BlockIndex, EvmStorageRead};
use leafage_evm_types::{
    Address, BlockId, BlockOverrides, BsrbRequest, BsrbRead, Bytes, CallRequest, DebankBlockContext,
    DebankMultiCallResp, DebankSimulateResp, DefaultFrame, JsonStorageKey, MultiCallResp,
    PreResult, H256, U256,
};

pub(super) fn addresses(input: impl IntoIterator<Item = Address>) -> RpcResult<()> {
    for address in input {
        projection::check_public_address(address)
            .map_err(|e| crate::error::database_rpc_err(e.to_string()))?;
    }
    Ok(())
}

fn overrides(value: &Option<StateOverride>) -> RpcResult<()> {
    addresses(value.iter().flat_map(|entries| entries.keys().copied()))
}

struct Guard<D: EvmStorageRead + BlockIndex + Send + Sync + 'static>(Api<TempoApiImpl<D>>);

// Keep jsonrpsee's typed positional and named parameter decoding on both routes.
macro_rules! guarded_routes {
    ($( $wire:literal => $name:ident($($arg:ident: $ty:ident $(<$inner:ty>)?),* $(,)?) -> $out:ty |$api:ident| $body:block );* $(;)?) => {
        #[rpc(server)]
        trait Guarded {
            $(#[method(name = $wire)]
            async fn $name(&self, $($arg: $ty $(<$inner>)?),*) -> RpcResult<$out>;)*
        }
        #[async_trait::async_trait]
        impl<D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static> GuardedServer for Guard<D> {
            $(async fn $name(&self, $($arg: $ty $(<$inner>)?),*) -> RpcResult<$out> {
                let $api = &self.0;
                $body
            })*
        }
    };
}

guarded_routes! {
    "eth_call" => eth_call(
        request: CallRequest,
        block_number: BlockId,
        state_override: Option<StateOverride>,
        block_overrides: Option<BlockOverrides>,
    ) -> Bytes |api| {
        addresses(request_addresses(&request))?;
        overrides(&state_override)?;
        EthApiServer::call(&api.execution(), request, block_number, state_override, block_overrides).await
    };
    "eth_multiCall" => eth_multi_call(
        requests: Vec<CallRequest>,
        block_number: BlockId,
        fast_fail: Option<bool>,
        use_parallel: Option<bool>,
        disable_cache: Option<bool>,
    ) -> MultiCallResp |api| {
        addresses(requests.iter().flat_map(multicall_addresses))?;
        EthApiServer::multi_call(&api.execution(), requests, block_number, fast_fail, use_parallel, disable_cache).await
    };
    "eth_getBalance" => eth_get_balance(address: Address, block_number: BlockId) -> U256 |api| {
        addresses([address])?;
        EthApiServer::get_balance(api, address, block_number).await
    };
    "eth_getCode" => eth_get_code(address: Address, block_number: BlockId) -> Bytes |api| {
        addresses([address])?;
        EthApiServer::get_code(api, address, block_number).await
    };
    "eth_getStorageAt" => eth_get_storage_at(
        address: Address,
        position: JsonStorageKey,
        block_number: BlockId,
    ) -> H256 |api| {
        addresses([address])?;
        EthApiServer::get_storage_at(api, address, position, block_number).await
    };
    "eth_getTransactionCount" => eth_get_transaction_count(
        address: Address,
        block_number: BlockId,
    ) -> U256 |api| {
        addresses([address])?;
        EthApiServer::get_transaction_count(api, address, block_number).await
    };
    "getAddressNonce" => debank_get_address_nonce(
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> U256 |api| {
        addresses([address])?;
        DebankApiServer::get_address_nonce(api, address, block_ctx).await
    };
    "getAddressBalance" => debank_get_address_balance(
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> U256 |api| {
        addresses([address])?;
        DebankApiServer::get_address_balance(api, address, block_ctx).await
    };
    "getAddressCode" => debank_get_address_code(
        address: Address,
        block_ctx: Option<DebankBlockContext>,
    ) -> Bytes |api| {
        addresses([address])?;
        DebankApiServer::get_address_code(api, address, block_ctx).await
    };
    "getStorageAt" => debank_get_storage_at(
        address: Address,
        position: JsonStorageKey,
        block_ctx: Option<DebankBlockContext>,
    ) -> H256 |api| {
        addresses([address])?;
        DebankApiServer::get_storage_at(api, address, position, block_ctx).await
    };
    "contractMultiCall" => debank_contract_multi_call(
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
        state_override: Option<StateOverride>,
        fast_fail: Option<bool>,
        use_parallel: Option<bool>,
        disable_cache: Option<bool>,
    ) -> DebankMultiCallResp |api| {
        addresses(requests.iter().flat_map(multicall_addresses))?;
        overrides(&state_override)?;
        DebankApiServer::contract_multi_call(&api.execution(), requests, block_ctx, block_overrides, state_override, fast_fail, use_parallel, disable_cache).await
    };
    "simulateTransactions" => debank_simulate_transactions(
        requests: Vec<CallRequest>,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
    ) -> DebankSimulateResp |api| {
        addresses(requests.iter().flat_map(request_addresses))?;
        api.tempo_simulate(requests, block_ctx, block_overrides).await
    };
    "estimateGas" => debank_estimate_gas(
        request: CallRequest,
        block_ctx: Option<DebankBlockContext>,
        block_overrides: Option<BlockOverrides>,
    ) -> U256 |api| {
        addresses(request_addresses(&request))?;
        api.tempo_estimate(request, block_ctx, block_overrides).await
    };
    "pre_traceMany" => pre_trace_many(
        tx_hash: Vec<CallRequest>,
        block_id: Option<BlockId>,
    ) -> Vec<PreResult> |api| {
        addresses(tx_hash.iter().flat_map(request_addresses))?;
        PreApiServer::trace_many(&api.execution(), tx_hash, block_id).await
    };
    "pre_traceCall" => pre_trace_call(
        request: CallRequest,
        block_id: Option<BlockId>,
    ) -> DefaultFrame |api| {
        addresses(request_addresses(&request))?;
        PreApiServer::trace_call(&api.execution(), request, block_id).await
    };
    "blockx_stateReadBatch" => blockx_state_read_batch(payload: Bytes) -> Bytes |api| {
        // Delegate malformed payloads too, preserving BlockX errors and metrics.
        if let Ok(batch) = BsrbRequest::decode(&payload) {
            addresses(batch.reads.iter().map(|r| match r {
                BsrbRead::AddressCode { address } | BsrbRead::StorageAt { address, .. } |
                BsrbRead::Balance { address } | BsrbRead::Nonce { address } => *address,
            }))?;
        }
        BlockxApiServer::state_read_batch(api, payload).await
    };
}

pub(crate) fn register<D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static>(
    module: &mut RpcModule<()>,
    api: Api<TempoApiImpl<D>>,
) -> std::io::Result<()> {
    let guarded = Guard(api).into_rpc();
    for method in guarded.method_names() {
        module
            .remove_method(method)
            .ok_or_else(|| std::io::Error::other(format!("missing RPC {method}")))?;
    }
    module.merge(guarded).map_err(std::io::Error::other)
}

#[cfg(test)]
pub(in crate::api_impl::tempo) fn test_rpc<
    D: EvmStorageRead + BlockIndex + Clone + Send + Sync + 'static,
>(
    api: Api<TempoApiImpl<D>>,
) -> RpcModule<()> {
    Guard(api).into_rpc().remove_context()
}
