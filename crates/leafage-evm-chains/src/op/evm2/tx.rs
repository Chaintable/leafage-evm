//! Transaction envelopes for OP Stack (`0x00..=0x04` Ethereum + `0x7E` Deposit) on `evm2`.

use alloy::{
    consensus::{Transaction, TxEip4844},
    eips::{eip2718::Typed2718, eip2930::AccessList, eip7702::SignedAuthorization},
    primitives::{Bytes, TxKind, B256, U256},
};
use evm2::ethereum::TxEnvelope;
use op_revm::transaction::deposit::DEPOSIT_TRANSACTION_TYPE;

/// EIP-2718 type byte for Optimism Deposit transactions (`0x7E`).
pub const DEPOSIT_TX_TYPE: u8 = DEPOSIT_TRANSACTION_TYPE;

/// Optimism `0x7E` Deposit transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpDepositTx {
    pub source_hash: B256,
    pub mint: Option<u128>,
    pub is_system_transaction: bool,
    pub to: TxKind,
    pub value: U256,
    pub gas_limit: u64,
    pub gas_price: u128,
    pub input: Bytes,
}

/// Transaction envelope executed by [`super::OpEvmTypes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpTxEnvelope {
    /// Standard Ethereum transaction (`0x00..=0x04`) with OP's `enveloped_tx` RLP bytes.
    Ethereum {
        base: TxEnvelope,
        enveloped_tx: Option<Bytes>,
        /// When `true`, post-execution beneficiary and OP fee-vault payouts are skipped
        /// (used for read-only calls whose state overlay is discarded).
        read_only: bool,
    },
    /// Optimism L1->L2 Deposit transaction (`0x7E`).
    Deposit { tx: OpDepositTx, read_only: bool },
}

impl OpTxEnvelope {
    /// Wraps a standard Ethereum transaction with an empty `Some(Bytes::new())` envelope
    /// (the standard RPC call shape).
    #[inline]
    pub fn from_ethereum(base: TxEnvelope) -> Self {
        Self::Ethereum {
            base,
            enveloped_tx: Some(Bytes::new()),
            read_only: false,
        }
    }

    /// Wraps a standard Ethereum transaction with explicit `enveloped_tx` bytes.
    #[inline]
    pub fn from_ethereum_with_enveloped(base: TxEnvelope, enveloped_tx: Option<Bytes>) -> Self {
        Self::Ethereum {
            base,
            enveloped_tx,
            read_only: false,
        }
    }

    /// Wraps an Optimism `0x7E` Deposit transaction.
    #[inline]
    pub fn from_deposit(tx: OpDepositTx) -> Self {
        Self::Deposit {
            tx,
            read_only: false,
        }
    }

    #[inline]
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.set_read_only(read_only);
        self
    }

    #[inline]
    pub fn set_read_only(&mut self, read_only: bool) {
        match self {
            Self::Ethereum { read_only: ro, .. } | Self::Deposit { read_only: ro, .. } => {
                *ro = read_only;
            }
        }
    }

    #[inline]
    pub const fn is_read_only(&self) -> bool {
        match self {
            Self::Ethereum { read_only, .. } | Self::Deposit { read_only, .. } => *read_only,
        }
    }

    #[inline]
    pub const fn enveloped_tx(&self) -> Option<&Bytes> {
        match self {
            Self::Ethereum { enveloped_tx, .. } => enveloped_tx.as_ref(),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    pub const fn as_ethereum(&self) -> Option<&TxEnvelope> {
        match self {
            Self::Ethereum { base, .. } => Some(base),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    pub const fn as_deposit(&self) -> Option<&OpDepositTx> {
        match self {
            Self::Deposit { tx, .. } => Some(tx),
            Self::Ethereum { .. } => None,
        }
    }

    #[inline]
    pub fn set_gas_limit(&mut self, gas_limit: u64) {
        match self {
            Self::Ethereum { base, .. } => match base {
                TxEnvelope::Legacy(tx) => tx.gas_limit = gas_limit,
                TxEnvelope::Eip2930(tx) => tx.gas_limit = gas_limit,
                TxEnvelope::Eip1559(tx) => tx.gas_limit = gas_limit,
                TxEnvelope::Eip4844(tx) => AsMut::<TxEip4844>::as_mut(tx).gas_limit = gas_limit,
                TxEnvelope::Eip7702(tx) => tx.gas_limit = gas_limit,
            },
            Self::Deposit { tx, .. } => tx.gas_limit = gas_limit,
        }
    }
}

impl Typed2718 for OpTxEnvelope {
    #[inline]
    fn ty(&self) -> u8 {
        match self {
            Self::Ethereum { base, .. } => base.ty(),
            Self::Deposit { .. } => DEPOSIT_TX_TYPE,
        }
    }
}

impl Transaction for OpTxEnvelope {
    #[inline]
    fn chain_id(&self) -> Option<u64> {
        match self {
            Self::Ethereum { base, .. } => base.chain_id(),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    fn nonce(&self) -> u64 {
        match self {
            Self::Ethereum { base, .. } => base.nonce(),
            Self::Deposit { .. } => 0,
        }
    }

    #[inline]
    fn gas_limit(&self) -> u64 {
        match self {
            Self::Ethereum { base, .. } => base.gas_limit(),
            Self::Deposit { tx, .. } => tx.gas_limit,
        }
    }

    #[inline]
    fn gas_price(&self) -> Option<u128> {
        match self {
            Self::Ethereum { base, .. } => base.gas_price(),
            Self::Deposit { tx, .. } => Some(tx.gas_price),
        }
    }

    #[inline]
    fn max_fee_per_gas(&self) -> u128 {
        match self {
            Self::Ethereum { base, .. } => base.max_fee_per_gas(),
            Self::Deposit { tx, .. } => tx.gas_price,
        }
    }

    #[inline]
    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        match self {
            Self::Ethereum { base, .. } => base.max_priority_fee_per_gas(),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        match self {
            Self::Ethereum { base, .. } => base.max_fee_per_blob_gas(),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    fn priority_fee_or_price(&self) -> u128 {
        match self {
            Self::Ethereum { base, .. } => base.priority_fee_or_price(),
            Self::Deposit { tx, .. } => tx.gas_price,
        }
    }

    #[inline]
    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        match self {
            Self::Ethereum { base, .. } => base.effective_gas_price(base_fee),
            Self::Deposit { tx, .. } => tx.gas_price,
        }
    }

    #[inline]
    fn is_dynamic_fee(&self) -> bool {
        match self {
            Self::Ethereum { base, .. } => base.is_dynamic_fee(),
            Self::Deposit { .. } => false,
        }
    }

    #[inline]
    fn kind(&self) -> TxKind {
        match self {
            Self::Ethereum { base, .. } => base.kind(),
            Self::Deposit { tx, .. } => tx.to,
        }
    }

    #[inline]
    fn is_create(&self) -> bool {
        match self {
            Self::Ethereum { base, .. } => base.is_create(),
            Self::Deposit { tx, .. } => tx.to.is_create(),
        }
    }

    #[inline]
    fn value(&self) -> U256 {
        match self {
            Self::Ethereum { base, .. } => base.value(),
            Self::Deposit { tx, .. } => tx.value,
        }
    }

    #[inline]
    fn input(&self) -> &Bytes {
        match self {
            Self::Ethereum { base, .. } => base.input(),
            Self::Deposit { tx, .. } => &tx.input,
        }
    }

    #[inline]
    fn access_list(&self) -> Option<&AccessList> {
        match self {
            Self::Ethereum { base, .. } => base.access_list(),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        match self {
            Self::Ethereum { base, .. } => base.blob_versioned_hashes(),
            Self::Deposit { .. } => None,
        }
    }

    #[inline]
    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        match self {
            Self::Ethereum { base, .. } => base.authorization_list(),
            Self::Deposit { .. } => None,
        }
    }
}
