use alloy::{
    consensus::{Transaction, Typed2718},
    eips::{eip2930::AccessList, eip7702::SignedAuthorization},
    primitives::{Bytes, ChainId, TxKind, B256, U256},
};
use evm2::ethereum::TxEnvelope;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BscTxEnv {
    pub base: TxEnvelope,
    pub is_system_transaction: bool,
    /// The executing block's millisecond timestamp (BEP-520 `Header.MilliTimestamp()`), read
    /// by the Jenner `0x70` precompile. It is block context evm2's `BlockEnv` has no room for;
    /// `None` falls back to `timestamp * 1000`, as go-bsc does.
    pub milli_timestamp: Option<u64>,
    /// The state changes are discarded, so the fee is not credited to the system address,
    /// which saves its database read.
    pub read_only: bool,
}

impl BscTxEnv {
    pub fn new(base: TxEnvelope) -> Self {
        Self {
            base,
            is_system_transaction: false,
            milli_timestamp: None,
            read_only: false,
        }
    }
}

impl From<TxEnvelope> for BscTxEnv {
    fn from(base: TxEnvelope) -> Self {
        Self::new(base)
    }
}

impl Typed2718 for BscTxEnv {
    fn ty(&self) -> u8 {
        self.base.ty()
    }
}

impl Transaction for BscTxEnv {
    fn chain_id(&self) -> Option<ChainId> {
        self.base.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.base.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.base.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.base.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.base.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.base.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.base.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.base.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.base.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.base.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.base.kind()
    }

    fn is_create(&self) -> bool {
        self.base.is_create()
    }

    fn value(&self) -> U256 {
        self.base.value()
    }

    fn input(&self) -> &Bytes {
        self.base.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.base.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.base.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.base.authorization_list()
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use alloy::{consensus::TxLegacy, primitives::Address};

    #[test]
    fn test_bsc_transaction_fields() {
        let bsc_tx = BscTxEnv {
            base: TxEnvelope::Legacy(TxLegacy {
                gas_limit: 10,
                gas_price: 100,
                to: TxKind::Call(Address::ZERO),
                ..Default::default()
            }),
            is_system_transaction: false,
            milli_timestamp: None,
            read_only: false,
        };

        assert_eq!(bsc_tx.ty(), 0);
        assert_eq!(bsc_tx.gas_limit(), 10);
        assert_eq!(bsc_tx.kind(), TxKind::Call(Address::ZERO));
    }
}
