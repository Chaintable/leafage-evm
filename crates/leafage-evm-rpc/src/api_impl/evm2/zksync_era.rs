//! zkSync is not served on evm2 yet: its executor still reads revm state.
//! The handlers keep their zkSync branches, which fail here.

use crate::api_impl::zksync_era::executor::SimulateEraTransactionResult;
use alloy::primitives::{Address, B256, U256};
use evm2::evm::DynDatabase;
use evm2::registry::HandlerResult;
use evm2::{EvmTypes, TxResult};

pub(crate) use crate::api_impl::zksync_era::bootloader;

pub(crate) fn execute_era_call<T: EvmTypes, DB: DynDatabase>(
    _db: &mut DB,
    _caller: Address,
    _to: Option<Address>,
    _data: &[u8],
    _gas_limit: u64,
) -> HandlerResult<TxResult<T>> {
    unimplemented!("zkSync calls on evm2")
}

pub(crate) fn simulate_era_transaction<DB: DynDatabase>(
    _db: DB,
    _caller: Address,
    _to: Option<Address>,
    _data: &[u8],
    _value: U256,
    _gas_limit: Option<u64>,
    _nonce: Option<u64>,
    _transaction_type: Option<u8>,
    _max_fee_per_gas: Option<u128>,
    _gas_price: Option<u128>,
    _block_number: u64,
    _block_timestamp: u64,
    _prev_block_hash: primitive_types::H256,
    _base_fee: u64,
    _gas_per_pubdata_byte: u64,
    _settlement_layer: u64,
    _tx_hash: B256,
    _cancel_token: tokio_util::sync::CancellationToken,
) -> Result<SimulateEraTransactionResult, String> {
    unimplemented!("zkSync simulation on evm2")
}

pub(crate) fn estimate_era_gas<DB: DynDatabase>(
    _db: &mut DB,
    _caller: Address,
    _to: Option<Address>,
    _data: &[u8],
    _value: U256,
    _block_number: u64,
    _block_timestamp: u64,
    _block_hash: Option<B256>,
    _base_fee: u64,
    _gas_per_pubdata_byte: u64,
    _cancel_token: tokio_util::sync::CancellationToken,
) -> Result<u64, String> {
    unimplemented!("zkSync gas estimation on evm2")
}
