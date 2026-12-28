//! Arbitrum transaction envelope and pricing helpers for `evm2`.

use crate::arbitrum::evm::PosterGasTx;
use crate::arbitrum::tx::{
    ArbitrumRetryTx, ArbitrumSubmitRetryableTx, ArbitrumTxContext, ARBITRUM_CONTRACT_TX_TYPE,
    ARBITRUM_RETRY_TX_TYPE, ARBITRUM_SUBMIT_RETRYABLE_TX_TYPE, ARBITRUM_UNSIGNED_TX_TYPE,
};
use alloy::consensus::{
    transaction::{Recovered, TxEip4844Variant},
    Transaction, TxEip1559, TxEip2930, TxLegacy,
};
use alloy::eips::{eip2718::Typed2718, eip2930::AccessList, eip7702::SignedAuthorization};
use alloy::primitives::{Bytes, TxKind, B256, U256};
use evm2::ethereum::{LazyTxEip7702, TxEnvelope};

/// Recovered Arbitrum `evm2` transaction.
pub type RecoveredArbitrumTx = Recovered<ArbitrumTxEnvelope>;

/// Inner transaction variant carried by [`ArbitrumTxEnvelope`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArbitrumEvm2TxVariant {
    /// Standard Ethereum L2 transaction (`0x00..=0x04`).
    Ethereum(TxEnvelope),
    /// Nitro `0x69` `SubmitRetryable` transaction.
    SubmitRetryable(ArbitrumSubmitRetryableTx),
    /// Nitro `0x68` `ArbitrumRetryTx` redeem transaction.
    RetryableRedeem(ArbitrumRetryTx),
}

/// Arbitrum transaction envelope executed by `evm2`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArbitrumTxEnvelope {
    pub variant: ArbitrumEvm2TxVariant,
    pub context: ArbitrumTxContext,
    /// True when an EIP-1559/4844/7702 RPC call omitted `maxPriorityFeePerGas`
    /// (`None`), preserving Nitro's `ToMessage` default-0 tip vs `revm`
    /// `effective_gas_price` and `poster_gas::fake_tx_bytes` random tip substitution.
    pub omit_priority_fee: bool,
    /// True when the transaction type aliases L1 sender addresses (`0x65`, `0x66`, `0x68`).
    pub aliases_caller: bool,
}

impl ArbitrumTxEnvelope {
    pub fn new_ethereum(
        inner: TxEnvelope,
        context: ArbitrumTxContext,
        omit_priority_fee: bool,
    ) -> Self {
        let aliases_caller = matches!(
            inner.ty(),
            ARBITRUM_UNSIGNED_TX_TYPE | ARBITRUM_CONTRACT_TX_TYPE | ARBITRUM_RETRY_TX_TYPE
        );
        Self {
            variant: ArbitrumEvm2TxVariant::Ethereum(inner),
            context,
            omit_priority_fee,
            aliases_caller,
        }
    }

    pub fn new_submit_retryable(tx: ArbitrumSubmitRetryableTx, context: ArbitrumTxContext) -> Self {
        Self {
            variant: ArbitrumEvm2TxVariant::SubmitRetryable(tx),
            context,
            omit_priority_fee: false,
            aliases_caller: false,
        }
    }

    pub fn new_retryable_redeem(tx: ArbitrumRetryTx, context: ArbitrumTxContext) -> Self {
        Self {
            variant: ArbitrumEvm2TxVariant::RetryableRedeem(tx),
            context,
            omit_priority_fee: false,
            aliases_caller: true,
        }
    }

    #[inline]
    pub const fn as_ethereum(&self) -> Option<&TxEnvelope> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => Some(tx),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_legacy(&self) -> Option<&TxLegacy> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.as_legacy(),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_eip2930(&self) -> Option<&TxEip2930> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.as_eip2930(),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_eip1559(&self) -> Option<&TxEip1559> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.as_eip1559(),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_eip4844(&self) -> Option<&TxEip4844Variant> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.as_eip4844(),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_eip7702(&self) -> Option<&LazyTxEip7702> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.as_eip7702(),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_submit_retryable(&self) -> Option<&ArbitrumSubmitRetryableTx> {
        match &self.variant {
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => Some(tx),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_retryable_redeem(&self) -> Option<&ArbitrumRetryTx> {
        match &self.variant {
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => Some(tx),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_submit_retryable(&self) -> bool {
        matches!(self.variant, ArbitrumEvm2TxVariant::SubmitRetryable(_))
    }

    #[inline]
    pub const fn is_retryable_redeem(&self) -> bool {
        matches!(self.variant, ArbitrumEvm2TxVariant::RetryableRedeem(_))
    }

    #[inline]
    pub fn is_zero_gas_price_retryable(&self) -> bool {
        self.as_retryable_redeem()
            .is_some_and(|retry| retry.gas_fee_cap.is_zero())
    }

    pub fn set_gas_limit(&mut self, gas_limit: u64) {
        match &mut self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => match tx {
                TxEnvelope::Legacy(inner) => inner.gas_limit = gas_limit,
                TxEnvelope::Eip2930(inner) => inner.gas_limit = gas_limit,
                TxEnvelope::Eip1559(inner) => inner.gas_limit = gas_limit,
                TxEnvelope::Eip4844(inner) => match inner {
                    TxEip4844Variant::TxEip4844(tx) => tx.gas_limit = gas_limit,
                    TxEip4844Variant::TxEip4844WithSidecar(tx) => tx.tx.gas_limit = gas_limit,
                },
                TxEnvelope::Eip7702(inner) => inner.gas_limit = gas_limit,
            },
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => tx.gas = gas_limit,
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.gas = gas_limit,
        }
    }

    /// Replicates `revm::TxEnv::effective_gas_price(basefee)` used by `validate_l2_basefee`
    /// and unpriced-call detection (`effective_gas_price(basefee) == 0`).
    #[inline]
    pub fn effective_gas_price_at(&self, basefee: u128) -> u128 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => {
                if !tx.is_dynamic_fee() || self.omit_priority_fee {
                    tx.max_fee_per_gas()
                } else {
                    let tip = tx.max_priority_fee_per_gas().unwrap_or(0);
                    tx.max_fee_per_gas().min(basefee.saturating_add(tip))
                }
            }
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => tx.gas_fee_cap.saturating_to::<u128>(),
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.gas_fee_cap.saturating_to::<u128>(),
        }
    }

    /// Nitro `msg.GasPrice`: an omitted `maxPriorityFeePerGas` defaults to 0
    /// (`min(maxFeePerGas, basefee)`), while fixed-price Legacy/EIP-2930 use `gas_price` verbatim.
    #[inline]
    pub fn nitro_message_gas_price(&self, basefee: u128) -> u128 {
        let effective = self.effective_gas_price_at(basefee);
        let fixed_price = matches!(self.ty(), 0x00 | 0x01);
        if !fixed_price && self.max_priority_fee_per_gas().is_none() {
            effective.min(basefee)
        } else {
            effective
        }
    }
}

impl Typed2718 for ArbitrumTxEnvelope {
    #[inline]
    fn ty(&self) -> u8 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.ty(),
            ArbitrumEvm2TxVariant::SubmitRetryable(_) => ARBITRUM_SUBMIT_RETRYABLE_TX_TYPE,
            ArbitrumEvm2TxVariant::RetryableRedeem(_) => ARBITRUM_RETRY_TX_TYPE,
        }
    }
}

impl Transaction for ArbitrumTxEnvelope {
    #[inline]
    fn chain_id(&self) -> Option<u64> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.chain_id(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => (!tx.chain_id.is_zero())
                .then(|| u64::try_from(tx.chain_id).ok())
                .flatten(),
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => (!tx.chain_id.is_zero())
                .then(|| u64::try_from(tx.chain_id).ok())
                .flatten(),
        }
    }

    #[inline]
    fn nonce(&self) -> u64 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.nonce(),
            ArbitrumEvm2TxVariant::SubmitRetryable(_) => 0,
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.nonce,
        }
    }

    #[inline]
    fn gas_limit(&self) -> u64 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.gas_limit(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => tx.gas,
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.gas,
        }
    }

    #[inline]
    fn gas_price(&self) -> Option<u128> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.gas_price(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => Some(tx.gas_fee_cap.saturating_to()),
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => Some(tx.gas_fee_cap.saturating_to()),
        }
    }

    #[inline]
    fn max_fee_per_gas(&self) -> u128 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.max_fee_per_gas(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => tx.gas_fee_cap.saturating_to(),
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.gas_fee_cap.saturating_to(),
        }
    }

    #[inline]
    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => {
                if self.omit_priority_fee && tx.is_dynamic_fee() {
                    None
                } else {
                    tx.max_priority_fee_per_gas()
                }
            }
            ArbitrumEvm2TxVariant::SubmitRetryable(_)
            | ArbitrumEvm2TxVariant::RetryableRedeem(_) => Some(0),
        }
    }

    #[inline]
    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.max_fee_per_blob_gas(),
            _ => None,
        }
    }

    #[inline]
    fn priority_fee_or_price(&self) -> u128 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => {
                if self.omit_priority_fee && tx.is_dynamic_fee() {
                    0
                } else {
                    tx.priority_fee_or_price()
                }
            }
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => tx.gas_fee_cap.saturating_to(),
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.gas_fee_cap.saturating_to(),
        }
    }

    #[inline]
    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        match base_fee {
            Some(bf) => self.nitro_message_gas_price(u128::from(bf)),
            None => self.max_fee_per_gas(),
        }
    }

    #[inline]
    fn is_dynamic_fee(&self) -> bool {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.is_dynamic_fee(),
            ArbitrumEvm2TxVariant::SubmitRetryable(_)
            | ArbitrumEvm2TxVariant::RetryableRedeem(_) => true,
        }
    }

    #[inline]
    fn kind(&self) -> TxKind {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.kind(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => {
                tx.retry_to.map_or(TxKind::Create, TxKind::Call)
            }
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => {
                tx.to.map_or(TxKind::Create, TxKind::Call)
            }
        }
    }

    #[inline]
    fn is_create(&self) -> bool {
        self.kind().is_create()
    }

    #[inline]
    fn value(&self) -> U256 {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.value(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => tx.retry_value,
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => tx.value,
        }
    }

    #[inline]
    fn input(&self) -> &Bytes {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.input(),
            ArbitrumEvm2TxVariant::SubmitRetryable(tx) => &tx.retry_data,
            ArbitrumEvm2TxVariant::RetryableRedeem(tx) => &tx.data,
        }
    }

    #[inline]
    fn access_list(&self) -> Option<&AccessList> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.access_list(),
            _ => None,
        }
    }

    #[inline]
    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.blob_versioned_hashes(),
            _ => None,
        }
    }

    #[inline]
    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        match &self.variant {
            ArbitrumEvm2TxVariant::Ethereum(tx) => tx.authorization_list(),
            _ => None,
        }
    }
}

impl PosterGasTx for ArbitrumTxEnvelope {
    #[inline]
    fn poster_tx_type(&self) -> u8 {
        self.ty()
    }

    #[inline]
    fn poster_gas_price(&self) -> u128 {
        self.max_fee_per_gas()
    }

    #[inline]
    fn poster_priority_fee(&self) -> Option<u128> {
        self.max_priority_fee_per_gas()
    }

    #[inline]
    fn poster_gas_limit(&self) -> u64 {
        Transaction::gas_limit(self)
    }

    #[inline]
    fn poster_kind(&self) -> TxKind {
        Transaction::kind(self)
    }

    #[inline]
    fn poster_value(&self) -> U256 {
        Transaction::value(self)
    }

    #[inline]
    fn poster_data(&self) -> &Bytes {
        self.input()
    }

    #[inline]
    fn poster_access_list(&self) -> &AccessList {
        static EMPTY_ACCESS_LIST: std::sync::LazyLock<AccessList> =
            std::sync::LazyLock::new(AccessList::default);
        self.access_list().unwrap_or(&EMPTY_ACCESS_LIST)
    }
}
