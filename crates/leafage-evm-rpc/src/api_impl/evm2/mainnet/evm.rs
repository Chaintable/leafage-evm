use crate::api_impl::evm2::api_impl::invalid_transaction_error;
use crate::api_impl::evm2::core::ChainCfg;
use crate::error::{database_rpc_err, invalid_params_rpc_err};
use alloy::consensus::transaction::Recovered;
use alloy::consensus::{
    TxEip1559, TxEip2930, TxEip4844, TxEip4844Variant, TxEip7702, TxLegacy, TxType,
};
use alloy::primitives::TxKind;
use alloy::rpc::types::TransactionRequest;
use evm2::ethereum::TxEnvelope;
use evm2::registry::HandlerError;
use evm2::{Evm, EvmTypes};
use jsonrpsee::core::RpcResult;
use leafage_evm_types::{CallRequest, H256, U256};

/// Helper type for representing the fees of a [CallRequest]
pub(crate) struct CallFees {
    /// EIP-1559 priority fee
    max_priority_fee_per_gas: Option<U256>,
    /// Unified gas price setting
    ///
    /// `gasPrice` for legacy,
    /// the effective gas price for EIP-1559
    gas_price: U256,
    /// Max Fee per Blob gas for EIP-4844 transactions
    max_fee_per_blob_gas: Option<U256>,
}

/// The fees of a call request, normalized as reth's `CallFees::ensure_fees`
/// does for `eth_call`: a dynamic-fee request is priced at its effective gas
/// price, `min(maxFeePerGas, baseFee + maxPriorityFeePerGas)`, with a missing
/// priority fee read as zero and a missing max fee as `baseFee + priority fee`.
pub(crate) fn ensure_fees(
    call_gas_price: Option<U256>,
    call_max_fee: Option<U256>,
    call_priority_fee: Option<U256>,
    block_base_fee: U256,
    blob_versioned_hashes: Option<&[H256]>,
    max_fee_per_blob_gas: Option<U256>,
    block_blob_fee: Option<U256>,
) -> RpcResult<CallFees> {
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
            Ok(CallFees {
                gas_price,
                max_priority_fee_per_gas: None,
                max_fee_per_blob_gas: has_blob_hashes.then_some(block_blob_fee).flatten(),
            })
        }
        (None, max_fee_per_gas, max_priority_fee_per_gas, None) => {
            // request for eip-1559 transaction
            let max_fee =
                effective_gas_price(max_fee_per_gas, max_priority_fee_per_gas, block_base_fee)?;

            let max_fee_per_blob_gas = has_blob_hashes.then_some(block_blob_fee).flatten();

            Ok(CallFees {
                gas_price: max_fee,
                max_priority_fee_per_gas,
                max_fee_per_blob_gas,
            })
        }
        (None, max_fee_per_gas, max_priority_fee_per_gas, Some(max_fee_per_blob_gas)) => {
            // request for eip-4844 transaction
            let max_fee =
                effective_gas_price(max_fee_per_gas, max_priority_fee_per_gas, block_base_fee)?;

            Ok(CallFees {
                gas_price: max_fee,
                max_priority_fee_per_gas,
                max_fee_per_blob_gas: Some(max_fee_per_blob_gas),
            })
        }
        _ => Err(invalid_params_rpc_err("Invalid fee parameters")),
    }
}

/// The gas price of a dynamic-fee request, as reth's `get_effective_gas_price`.
///
/// A max fee below the base fee is rejected unless both fees are zero, and a
/// priority fee above the max fee is rejected; the errors are the ones evm2
/// reports when its own fee checks fail.
fn effective_gas_price(
    max_fee_per_gas: Option<U256>,
    max_priority_fee_per_gas: Option<U256>,
    block_base_fee: U256,
) -> RpcResult<U256> {
    let priority_fee = max_priority_fee_per_gas.unwrap_or(U256::ZERO);
    let tip_too_high = || invalid_params_rpc_err("max priority fee per gas higher than 2^256-1");
    match max_fee_per_gas {
        Some(max_fee) => {
            if !(max_fee.is_zero() && priority_fee.is_zero()) && max_fee < block_base_fee {
                return Err(invalid_transaction_error(
                    &HandlerError::FeeCapLessThanBaseFee {
                        max_fee_per_gas: max_fee,
                        base_fee: block_base_fee,
                    },
                ));
            }
            if max_fee < priority_fee {
                return Err(invalid_transaction_error(
                    &HandlerError::PriorityFeeGreaterThanMaxFee,
                ));
            }
            Ok(max_fee.min(
                block_base_fee
                    .checked_add(priority_fee)
                    .ok_or_else(tip_too_high)?,
            ))
        }
        None => block_base_fee
            .checked_add(priority_fee)
            .ok_or_else(tip_too_high),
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
    )?;

    let max_gas_limit = cfg_env
        .tx_gas_limit_cap
        .filter(|&cap| cap != 0)
        .unwrap_or(block_env.gas_limit.saturating_to());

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
    // A dynamic-fee transaction without a priority fee is priced at its max
    // fee, which ensure_fees already lowered to the effective gas price.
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

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_types::DebankErrorCode;

    const BASE_FEE: u64 = 600;

    fn fees(
        gas_price: Option<u64>,
        max_fee: Option<u64>,
        priority_fee: Option<u64>,
    ) -> RpcResult<(U256, Option<U256>)> {
        ensure_fees(
            gas_price.map(U256::from),
            max_fee.map(U256::from),
            priority_fee.map(U256::from),
            U256::from(BASE_FEE),
            None,
            None,
            None,
        )
        .map(|fees| (fees.gas_price, fees.max_priority_fee_per_gas))
    }

    fn price(gas_price: Option<u64>, max_fee: Option<u64>, priority_fee: Option<u64>) -> u64 {
        fees(gas_price, max_fee, priority_fee).unwrap().0.to()
    }

    /// Dynamic fees are priced like reth's eth_call: a missing priority fee is
    /// zero and a missing max fee is the base fee plus the priority fee.
    #[test]
    fn dynamic_fees_are_priced_at_the_effective_gas_price() {
        assert_eq!(price(None, Some(2_000), None), BASE_FEE);
        assert_eq!(price(None, None, Some(1_000)), BASE_FEE + 1_000);
        assert_eq!(price(None, Some(2_000), Some(1_000)), BASE_FEE + 1_000);
        assert_eq!(price(None, Some(1_200), Some(1_000)), 1_200);
        assert_eq!(price(None, Some(BASE_FEE), None), BASE_FEE);
        // Zero fees skip the base fee check.
        assert_eq!(price(None, Some(0), Some(0)), 0);
        assert_eq!(price(None, Some(0), None), 0);
        // Legacy and fee-less requests are unchanged.
        assert_eq!(price(Some(1), None, None), 1);
        assert_eq!(price(None, None, None), 0);
    }

    #[test]
    fn dynamic_fees_below_the_base_fee_or_under_the_tip_are_rejected() {
        let code = |res: RpcResult<(U256, Option<U256>)>| res.unwrap_err().code();
        assert_eq!(
            code(fees(None, Some(BASE_FEE - 1), None)),
            DebankErrorCode::EvmFailed as i32
        );
        assert_eq!(
            code(fees(None, Some(1), Some(0))),
            DebankErrorCode::EvmFailed as i32
        );
        assert_eq!(
            code(fees(None, Some(2_000), Some(2_001))),
            DebankErrorCode::EvmFailed as i32
        );
        assert_eq!(
            code(fees(Some(1), Some(2_000), None)),
            jsonrpsee::types::error::INVALID_PARAMS_CODE
        );
        let err = fees(None, Some(1), None).unwrap_err();
        assert!(err.message().contains("base fee"), "{}", err.message());
    }
}
