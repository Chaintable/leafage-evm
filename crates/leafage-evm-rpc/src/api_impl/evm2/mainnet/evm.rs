use crate::api_impl::evm2::core::ChainCfg;
use crate::error::{database_rpc_err, invalid_params_rpc_err};
use alloy::consensus::transaction::Recovered;
use alloy::consensus::{
    TxEip1559, TxEip2930, TxEip4844, TxEip4844Variant, TxEip7702, TxLegacy, TxType,
};
use alloy::primitives::TxKind;
use alloy::rpc::types::TransactionRequest;
use evm2::ethereum::TxEnvelope;
use evm2::{Evm, EvmFeatures, EvmTypes};
use jsonrpsee::core::RpcResult;
use leafage_evm_types::{CallRequest, H256, U256};

/// Helper type for representing the fees of a [CallRequest]
pub(crate) struct CallFees {
    /// EIP-1559 priority fee
    max_priority_fee_per_gas: Option<U256>,
    /// Unified gas price setting
    ///
    /// Will be the configured `basefee` if unset in the request
    ///
    /// `gasPrice` for legacy,
    /// `maxFeePerGas` for EIP-1559
    gas_price: U256,
    /// Max Fee per Blob gas for EIP-4844 transactions
    max_fee_per_blob_gas: Option<U256>,
}

pub(crate) fn ensure_fees(
    call_gas_price: Option<U256>,
    call_max_fee: Option<U256>,
    call_priority_fee: Option<U256>,
    block_base_fee: U256,
    blob_versioned_hashes: Option<&[H256]>,
    max_fee_per_blob_gas: Option<U256>,
    block_blob_fee: Option<U256>,
) -> Option<CallFees> {
    let has_blob_hashes = blob_versioned_hashes
        .as_ref()
        .map(|blobs| !blobs.is_empty())
        .unwrap_or(false);

    match (
        call_gas_price,
        call_max_fee,
        call_priority_fee,
        max_fee_per_blob_gas,
    ) {
        (gas_price, None, None, None) => {
            // either legacy transaction or no fee fields are specified
            // when no fields are specified, set gas price to zero
            let gas_price = gas_price.unwrap_or(U256::ZERO);
            Some(CallFees {
                gas_price,
                max_priority_fee_per_gas: None,
                max_fee_per_blob_gas: has_blob_hashes.then_some(block_blob_fee).flatten(),
            })
        }
        (None, max_fee_per_gas, max_priority_fee_per_gas, None) => {
            // request for eip-1559 transaction
            let max_fee = max_fee_per_gas.unwrap_or(block_base_fee);

            let max_fee_per_blob_gas = has_blob_hashes.then_some(block_blob_fee).flatten();

            Some(CallFees {
                gas_price: max_fee,
                max_priority_fee_per_gas,
                max_fee_per_blob_gas,
            })
        }
        (None, max_fee_per_gas, max_priority_fee_per_gas, Some(max_fee_per_blob_gas)) => {
            // request for eip-4844 transaction
            let max_fee = max_fee_per_gas.unwrap_or(block_base_fee);

            Some(CallFees {
                gas_price: max_fee,
                max_priority_fee_per_gas,
                max_fee_per_blob_gas: Some(max_fee_per_blob_gas),
            })
        }
        _ => None,
    }
}

pub(crate) fn create_mainnet_txn_env<T: EvmTypes, SpecId>(
    cfg_env: &ChainCfg<SpecId>,
    request: CallRequest,
    evm: &mut Evm<'_, T>,
    origin_chain_id: u64,
) -> RpcResult<Recovered<TxEnvelope>> {
    let block_env = evm.block();
    let tx_type = if request.authorization_list.is_some() {
        TxType::Eip7702
    } else if request.sidecar.is_some() || request.max_fee_per_blob_gas.is_some() {
        TxType::Eip4844
    } else if request.max_fee_per_gas.is_some() || request.max_priority_fee_per_gas.is_some() {
        TxType::Eip1559
    } else if request.access_list.is_some() {
        TxType::Eip2930
    } else {
        TxType::Legacy
    };

    let TransactionRequest {
        from,
        to,
        gas_price,
        max_fee_per_gas,
        max_priority_fee_per_gas,
        max_fee_per_blob_gas,
        gas,
        value,
        input,
        chain_id,
        access_list,
        blob_versioned_hashes,
        authorization_list,
        ..
    } = request.inner;

    let CallFees {
        max_priority_fee_per_gas,
        gas_price,
        max_fee_per_blob_gas,
    } = ensure_fees(
        gas_price.map(U256::from),
        max_fee_per_gas.map(U256::from),
        max_priority_fee_per_gas.map(U256::from),
        block_env.basefee,
        blob_versioned_hashes.as_deref(),
        max_fee_per_blob_gas.map(U256::from),
        Some(block_env.blob_basefee),
    )
    .ok_or_else(|| invalid_params_rpc_err("Invalid fee parameters"))?;

    let mut max_gas_limit = cfg_env
        .tx_gas_limit_cap
        .filter(|&cap| cap != 0)
        .unwrap_or(block_env.gas_limit.saturating_to());
    if evm.version().feature(EvmFeatures::EIP8037) {
        max_gas_limit = max_gas_limit.min(evm.version().tx_total_gas_cap);
    }

    let gas_limit = gas.map_or(max_gas_limit, |g| g.min(max_gas_limit));

    let caller = from.unwrap_or_default();

    let chain_id = chain_id.unwrap_or(origin_chain_id);

    let nonce = evm
        .read_account_info(&caller)
        .map_err(|e| database_rpc_err(format!("get nonce failed: {e}")))?
        .map(|acc| acc.nonce)
        .unwrap_or_default();

    let gas_limit = gas_limit
        .try_into()
        .map_err(|_| invalid_params_rpc_err("Invalid gas parameters"))?;
    let gas_price = gas_price.saturating_to();
    // revm prices a dynamic-fee transaction without a priority fee at its max fee.
    let max_priority_fee_per_gas =
        max_priority_fee_per_gas.map_or(gas_price, |v| v.saturating_to());
    let to = to.unwrap_or(TxKind::Create);
    let value = value.unwrap_or_default();
    let input = input.into_input().unwrap_or_default();
    let access_list = access_list.unwrap_or_default();
    let env = match tx_type {
        TxType::Legacy => TxEnvelope::Legacy(TxLegacy {
            chain_id: Some(chain_id),
            nonce,
            gas_price,
            gas_limit,
            to,
            value,
            input,
        }),
        TxType::Eip2930 => TxEnvelope::Eip2930(TxEip2930 {
            chain_id,
            nonce,
            gas_price,
            gas_limit,
            to,
            value,
            access_list,
            input,
        }),
        TxType::Eip1559 => TxEnvelope::Eip1559(TxEip1559 {
            chain_id,
            nonce,
            gas_limit,
            max_fee_per_gas: gas_price,
            max_priority_fee_per_gas,
            to,
            value,
            access_list,
            input,
        }),
        // A blob or set-code transaction cannot create a contract.
        TxType::Eip4844 => TxEnvelope::Eip4844(TxEip4844Variant::TxEip4844(TxEip4844 {
            chain_id,
            nonce,
            gas_limit,
            max_fee_per_gas: gas_price,
            max_priority_fee_per_gas,
            to: to.to().copied().ok_or_else(|| {
                invalid_params_rpc_err("blob transaction is a create transaction")
            })?,
            value,
            access_list,
            blob_versioned_hashes: blob_versioned_hashes.unwrap_or_default(),
            max_fee_per_blob_gas: max_fee_per_blob_gas
                .map(|v| v.saturating_to())
                .unwrap_or_default(),
            input,
        })),
        TxType::Eip7702 => TxEnvelope::Eip7702(
            TxEip7702 {
                chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: gas_price,
                max_priority_fee_per_gas,
                to: to.to().copied().ok_or_else(|| {
                    invalid_params_rpc_err("EIP-7702 authorization list has invalid fields")
                })?,
                value,
                access_list,
                authorization_list: authorization_list.unwrap_or_default(),
                input,
            }
            .into(),
        ),
    };

    Ok(Recovered::new_unchecked(env, caller))
}
