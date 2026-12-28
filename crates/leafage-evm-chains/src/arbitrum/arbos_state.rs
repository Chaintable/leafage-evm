//! Read ArbOS pricing values straight from replica state.
//!
//! Nitro keeps all ArbOS internal state in the storage of one fictional account
//! (`types.ArbosStateAddress`), partitioned into subspaces by a keccak "page"
//! scheme (`arbos/storage/storage.go`):
//!
//! ```text
//! subspace.storageKey = keccak256(parent.storageKey ++ id)   // root key is empty
//! slot(offset)        = keccak256(storageKey ++ key[:31])[:31] ++ key[31]
//!                       where key = uint256(offset) big-endian
//! ```
//!
//! Reading these slots via [`revm::DatabaseRef::storage_ref`] is exactly what
//! `eth_getStorageAt` does (the storage wrapper keccak-hashes both the address
//! and the slot before hitting the DB). The layout is an ArbOS global — it does
//! not depend on chain id / DAC mode / gas token — so one implementation serves
//! every Orbit chain. Offsets can only change across an ArbOS *major* version;
//! the layout-check test in the design doc guards that before enabling a chain.

use crate::arbitrum::evm::PosterGasTx;
use crate::arbitrum::tx::nitro_message_gas_price;
use once_cell::sync::Lazy;
use revm::context_interface::transaction::Transaction;
use revm::primitives::{address, keccak256, Address, Bytes, B256, U256};
use revm::{Database, DatabaseRef};
use std::fmt::Debug;

/// `types.ArbosStateAddress`: the account whose storage holds all ArbOS state.
pub const ARBOS_STATE_ADDRESS: Address = address!("a4b05fffffffffffffffffffffffffffffffffff");
/// Dedicated storage account for delayed-message / transaction filtering state.
pub const FILTERED_TRANSACTIONS_STATE_ADDRESS: Address =
    address!("a4b0500000000000000000000000000000000001");

// Subspace ids (`arbos/arbosState/arbosstate.go`).
pub(crate) const L1_PRICING_SUBSPACE: &[u8] = &[0];
pub(crate) const L2_PRICING_SUBSPACE: &[u8] = &[1];
pub(crate) const RETRYABLE_SUBSPACE: &[u8] = &[2];
pub(crate) const ADDRESS_TABLE_SUBSPACE: &[u8] = &[3];
pub(crate) const CHAIN_OWNER_SUBSPACE: &[u8] = &[4];
pub(crate) const SEND_MERKLE_SUBSPACE: &[u8] = &[5];
pub(crate) const BLOCKHASHES_SUBSPACE: &[u8] = &[6];
pub(crate) const CHAIN_CONFIG_SUBSPACE: &[u8] = &[7];
pub(crate) const PROGRAMS_SUBSPACE: &[u8] = &[8];
pub(crate) const FEATURES_SUBSPACE: &[u8] = &[9];
pub(crate) const NATIVE_TOKEN_OWNER_SUBSPACE: &[u8] = &[10];
pub(crate) const TRANSACTION_FILTERER_SUBSPACE: &[u8] = &[11];
pub(crate) const BATCH_POSTER_TABLE_SUBSPACE: &[u8] = &[0];
pub(crate) const STYLUS_PARAMS_KEY: &[u8] = &[0];
pub(crate) const BATCH_POSTER_ADDRS_KEY: &[u8] = &[0];
pub(crate) const BATCH_POSTER_INFO_KEY: &[u8] = &[1];

// Offsets within their respective storage spaces.
const PRICE_PER_UNIT_OFFSET: u64 = 7; // L1PricingState
const MIN_BASE_FEE_WEI_OFFSET: u64 = 3; // L2PricingState
pub(crate) const BROTLI_COMPRESSION_LEVEL_OFFSET: u64 = 7; // root ArbOS storage
pub(crate) const ARBOS_VERSION_OFFSET: u64 = 0;
pub(crate) const UPGRADE_VERSION_OFFSET: u64 = 1;
pub(crate) const UPGRADE_TIMESTAMP_OFFSET: u64 = 2;
pub(crate) const NETWORK_FEE_ACCOUNT_OFFSET: u64 = 3;
pub(crate) const GENESIS_BLOCK_NUM_OFFSET: u64 = 5;
pub(crate) const INFRA_FEE_ACCOUNT_OFFSET: u64 = 6;
pub(crate) const NATIVE_TOKEN_ENABLED_FROM_TIME_OFFSET: u64 = 8;
pub(crate) const TRANSACTION_FILTERING_ENABLED_FROM_TIME_OFFSET: u64 = 9;
pub(crate) const FILTERED_FUNDS_RECIPIENT_OFFSET: u64 = 10;
pub(crate) const COLLECT_TIPS_OFFSET: u64 = 11;
pub(crate) const L1_PAY_REWARDS_TO_OFFSET: u64 = 0;
pub(crate) const L1_EQUILIBRATION_UNITS_OFFSET: u64 = 1;
pub(crate) const L1_INERTIA_OFFSET: u64 = 2;
pub(crate) const L1_PER_UNIT_REWARD_OFFSET: u64 = 3;
pub(crate) const L1_LAST_UPDATE_TIME_OFFSET: u64 = 4;
pub(crate) const L1_FUNDS_DUE_FOR_REWARDS_OFFSET: u64 = 5;
pub(crate) const L1_UNITS_SINCE_UPDATE_OFFSET: u64 = 6;
pub(crate) const L1_PRICE_PER_UNIT_OFFSET: u64 = PRICE_PER_UNIT_OFFSET;
pub(crate) const L1_LAST_SURPLUS_OFFSET: u64 = 8;
pub(crate) const L1_PER_BATCH_GAS_COST_OFFSET: u64 = 9;
pub(crate) const L1_AMORTIZED_COST_CAP_BIPS_OFFSET: u64 = 10;
pub(crate) const L1_FEES_AVAILABLE_OFFSET: u64 = 11;
pub(crate) const L1_GAS_FLOOR_PER_TOKEN_OFFSET: u64 = 12;
pub(crate) const BATCH_POSTER_TOTAL_FUNDS_DUE_OFFSET: u64 = 0;
pub(crate) const BATCH_POSTER_FUNDS_DUE_OFFSET: u64 = 0;
pub(crate) const BATCH_POSTER_PAY_TO_OFFSET: u64 = 1;
pub(crate) const L2_SPEED_LIMIT_PER_SECOND_OFFSET: u64 = 0;
pub(crate) const L2_PER_BLOCK_GAS_LIMIT_OFFSET: u64 = 1;
pub(crate) const L2_BASE_FEE_WEI_OFFSET: u64 = 2;
pub(crate) const L2_MIN_BASE_FEE_WEI_OFFSET: u64 = MIN_BASE_FEE_WEI_OFFSET;
pub(crate) const L2_GAS_BACKLOG_OFFSET: u64 = 4;
pub(crate) const L2_PRICING_INERTIA_OFFSET: u64 = 5;
pub(crate) const L2_BACKLOG_TOLERANCE_OFFSET: u64 = 6;
pub(crate) const L2_PER_TX_GAS_LIMIT_OFFSET: u64 = 7;
const RETRYABLE_LIFETIME_SECONDS: u64 = 7 * 24 * 60 * 60;
/// Nitro `arbostypes.MaxL2MessageSize`; submit-retryable parsing rejects larger calldata.
const MAX_RETRYABLE_CALLDATA_SIZE: u64 = 256 * 1024;
/// Nitro `ArbosVersion_40`: first version where the EIP-7623 calldata price
/// increase feature can be enabled (`arbos/tx_processor.go`).
const ARBOS_VERSION_INCREASED_CALLDATA_PRICE: u64 = 40;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArbRetryableInfo {
    pub timeout: u64,
    pub from: Address,
    pub to: Option<Address>,
    pub value: U256,
    pub beneficiary: Address,
    pub tries: u64,
    pub data: Bytes,
}

/// `subspace.storageKey = keccak256(parent.storageKey ++ id)`.
fn subspace_key(parent_key: &[u8], id: &[u8]) -> [u8; 32] {
    keccak256([parent_key, id].concat()).0
}

/// `mapAddress`: keep the low byte of the key verbatim, hash the rest with the
/// storage key. `key = uint256(offset)` big-endian.
pub(crate) fn slot_for_key(storage_key: &[u8], key: [u8; 32]) -> U256 {
    let mut input = Vec::with_capacity(storage_key.len() + 31);
    input.extend_from_slice(storage_key);
    input.extend_from_slice(&key[..31]);
    let hashed = keccak256(&input).0;
    let mut slot = [0u8; 32];
    slot[..31].copy_from_slice(&hashed[..31]);
    slot[31] = key[31];
    U256::from_be_bytes::<32>(slot)
}

/// `mapAddress`: keep the low byte of the key verbatim, hash the rest with the
/// storage key. `key = uint256(offset)` big-endian.
pub(crate) fn slot_at(storage_key: &[u8], offset: u64) -> U256 {
    slot_for_key(storage_key, U256::from(offset).to_be_bytes::<32>())
}

pub(crate) fn child_key(parent_key: &[u8], id: &[u8]) -> [u8; 32] {
    subspace_key(parent_key, id)
}

static PRICE_PER_UNIT_SLOT: Lazy<U256> = Lazy::new(|| {
    slot_at(
        &subspace_key(&[], L1_PRICING_SUBSPACE),
        PRICE_PER_UNIT_OFFSET,
    )
});
static MIN_BASE_FEE_SLOT: Lazy<U256> = Lazy::new(|| {
    slot_at(
        &subspace_key(&[], L2_PRICING_SUBSPACE),
        MIN_BASE_FEE_WEI_OFFSET,
    )
});
static BROTLI_LEVEL_SLOT: Lazy<U256> = Lazy::new(|| slot_at(&[], BROTLI_COMPRESSION_LEVEL_OFFSET));
static ARBOS_VERSION_SLOT: Lazy<U256> = Lazy::new(|| slot_at(&[], ARBOS_VERSION_OFFSET));
static COLLECT_TIPS_SLOT: Lazy<U256> = Lazy::new(|| slot_at(&[], COLLECT_TIPS_OFFSET));
static FEATURES_SLOT: Lazy<U256> = Lazy::new(|| slot_at(&subspace_key(&[], FEATURES_SUBSPACE), 0));
static BLOCKHASHES_KEY: Lazy<[u8; 32]> = Lazy::new(|| subspace_key(&[], BLOCKHASHES_SUBSPACE));
static BLOCKHASHES_L1_BLOCK_NUMBER_SLOT: Lazy<U256> = Lazy::new(|| slot_at(&*BLOCKHASHES_KEY, 0));
static GENESIS_BLOCK_NUM_SLOT: Lazy<U256> = Lazy::new(|| slot_at(&[], GENESIS_BLOCK_NUM_OFFSET));
static NETWORK_FEE_ACCOUNT_SLOT: Lazy<U256> =
    Lazy::new(|| slot_at(&[], NETWORK_FEE_ACCOUNT_OFFSET));

/// Reads the next L1 block number recorded in ArbOS `Blockhashes` state while
/// preserving the concrete database error for execution callers.
pub(crate) fn read_blockhashes_l1_block_number<DB: Database>(
    db: &mut DB,
) -> Result<u64, DB::Error> {
    db.storage(ARBOS_STATE_ADDRESS, *BLOCKHASHES_L1_BLOCK_NUMBER_SLOT)
        .map(|value| value.saturating_to::<u64>())
}

/// The three ArbOS pricing values posterGas estimation needs.
#[derive(Debug, Clone, Copy)]
pub struct ArbPricing {
    /// L1 price per calldata unit, in wei (dynamic, updates per block).
    pub price_per_unit: U256,
    /// L2 minimum base fee, in wei (static).
    pub min_base_fee: U256,
    /// Brotli compression level used for L1 posting (static).
    pub brotli_level: u64,
}

impl ArbPricing {
    fn from_values(price_per_unit: U256, min_base_fee: U256, brotli_raw: U256) -> Self {
        // A zero price makes posting free, but Nitro still counts calldata units.
        Self {
            price_per_unit,
            min_base_fee,
            brotli_level: brotli_raw.wrapping_to::<u64>().min(11),
        }
    }

    pub(crate) fn read_from_db<DB: Database>(db: &mut DB) -> Result<Option<Self>, DB::Error> {
        let price_per_unit = db.storage(ARBOS_STATE_ADDRESS, *PRICE_PER_UNIT_SLOT)?;
        let min_base_fee = db.storage(ARBOS_STATE_ADDRESS, *MIN_BASE_FEE_SLOT)?;
        let brotli_raw = db.storage(ARBOS_STATE_ADDRESS, *BROTLI_LEVEL_SLOT)?;
        Ok(Some(Self::from_values(
            price_per_unit,
            min_base_fee,
            brotli_raw,
        )))
    }

    pub fn read_from_evm2_state(
        state: &mut evm2::evm::State<'_>,
    ) -> evm2::evm::DbResult<Option<Self>> {
        let price_per_unit =
            state.storage_slot_untracked(&ARBOS_STATE_ADDRESS, &PRICE_PER_UNIT_SLOT)?;
        let min_base_fee =
            state.storage_slot_untracked(&ARBOS_STATE_ADDRESS, &MIN_BASE_FEE_SLOT)?;
        let brotli_raw = state.storage_slot_untracked(&ARBOS_STATE_ADDRESS, &BROTLI_LEVEL_SLOT)?;
        Ok(Some(Self::from_values(
            price_per_unit,
            min_base_fee,
            brotli_raw,
        )))
    }
}

/// Storage slot reader underlying [`ArbStateReader`] across both `revm` and `evm2`.
pub trait ArbSlotReader {
    type Error;
    fn read_arbos_storage(&self, address: Address, slot: U256) -> Result<U256, Self::Error>;
}

// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
impl<T: DatabaseRef + ?Sized> ArbSlotReader for T {
    type Error = T::Error;

    #[inline]
    fn read_arbos_storage(&self, address: Address, slot: U256) -> Result<U256, Self::Error> {
        self.storage_ref(address, slot)
    }
}

/// Zero-cost adapter exposing [`ArbStateReader`] over any `evm2::evm::DatabaseRef`.
#[derive(Clone, Copy, Debug)]
pub struct Evm2SlotReader<'a, DB: ?Sized>(pub &'a DB);

impl<DB: evm2::evm::DatabaseRef + ?Sized> ArbSlotReader for Evm2SlotReader<'_, DB> {
    type Error = DB::Error;

    #[inline]
    fn read_arbos_storage(&self, address: Address, slot: U256) -> Result<U256, Self::Error> {
        self.0.get_storage(&address, &slot)
    }
}

/// Mutable `evm2::State` helpers that read ArbOS configuration slots without
/// warming or materializing accounts in the transaction overlay.
pub mod evm2_arbos {
    use super::*;

    #[inline]
    pub fn try_arbos_version(state: &mut evm2::evm::State<'_>) -> evm2::evm::DbResult<u64> {
        state
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &ARBOS_VERSION_SLOT)
            .map(|value| value.wrapping_to::<u64>())
    }

    #[inline]
    pub fn try_is_calldata_price_increase_enabled(
        state: &mut evm2::evm::State<'_>,
        arbos_version: u64,
    ) -> evm2::evm::DbResult<bool> {
        if arbos_version < ARBOS_VERSION_INCREASED_CALLDATA_PRICE {
            return Ok(false);
        }
        state
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &FEATURES_SLOT)
            .map(|value| value.bit(0))
    }

    #[inline]
    pub fn try_collect_tips(
        state: &mut evm2::evm::State<'_>,
        arbos_version: u64,
    ) -> evm2::evm::DbResult<bool> {
        if arbos_version == 9 {
            return Ok(true);
        }
        if arbos_version < 60 {
            return Ok(false);
        }
        state
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &COLLECT_TIPS_SLOT)
            .map(|value| !value.is_zero())
    }

    #[inline]
    pub fn try_blockhashes_l1_block_number(
        state: &mut evm2::evm::State<'_>,
    ) -> evm2::evm::DbResult<u64> {
        state
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &BLOCKHASHES_L1_BLOCK_NUMBER_SLOT)
            .map(|value| value.saturating_to::<u64>())
    }

    #[inline]
    pub fn try_l1_block_hash(
        state: &mut evm2::evm::State<'_>,
        number: u64,
    ) -> evm2::evm::DbResult<B256> {
        let slot = slot_at(&*BLOCKHASHES_KEY, 1 + number % 256);
        state
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &slot)
            .map(|value| B256::from(value.to_be_bytes::<32>()))
    }

    #[inline]
    pub fn try_network_fee_account(
        state: &mut evm2::evm::State<'_>,
    ) -> evm2::evm::DbResult<Address> {
        state
            .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &NETWORK_FEE_ACCOUNT_SLOT)
            .map(address_from_word)
    }

    #[inline]
    pub fn try_genesis_block_num(state: &mut evm2::evm::State<'_>) -> evm2::evm::DbResult<U256> {
        state.storage_slot_untracked(&ARBOS_STATE_ADDRESS, &GENESIS_BLOCK_NUM_SLOT)
    }

    pub fn read_retryable_info(
        state: &mut evm2::evm::State<'_>,
        ticket_id: B256,
    ) -> Result<Option<ArbRetryableInfo>, String> {
        let retryables_key = child_key(&[], RETRYABLE_SUBSPACE);
        let retryable_key = child_key(&retryables_key, ticket_id.as_slice());
        let read_slot = |state: &mut evm2::evm::State<'_>, key: &[u8], offset: u64| {
            let slot = slot_at(key, offset);
            state
                .storage_slot_untracked(&ARBOS_STATE_ADDRESS, &slot)
                .map_err(|err| format!("{err:?}"))
        };
        let timeout = read_slot(state, &retryable_key, 5)?.wrapping_to::<u64>();
        if timeout == 0 {
            return Ok(None);
        }
        let windows_left = read_slot(state, &retryable_key, 6)?.wrapping_to::<u64>();
        let timeout =
            timeout.saturating_add(windows_left.saturating_mul(RETRYABLE_LIFETIME_SECONDS));
        let tries = read_slot(state, &retryable_key, 0)?.wrapping_to::<u64>();
        let from = address_from_word(read_slot(state, &retryable_key, 1)?);
        let to_raw = read_slot(state, &retryable_key, 2)?;
        let to = if to_raw == (U256::from(1u8) << 255) {
            None
        } else {
            Some(address_from_word(to_raw))
        };
        let value = read_slot(state, &retryable_key, 3)?;
        let beneficiary = address_from_word(read_slot(state, &retryable_key, 4)?);
        let calldata_key = child_key(&retryable_key, &[1]);
        let size = read_slot(state, &calldata_key, 0)?.wrapping_to::<u64>();
        if size > MAX_RETRYABLE_CALLDATA_SIZE {
            return Err(format!(
                "retryable calldata size {size} exceeds maximum {MAX_RETRYABLE_CALLDATA_SIZE}"
            ));
        }
        let mut bytes = Vec::with_capacity(size as usize);
        let mut bytes_left = size;
        let mut offset = 1;
        while bytes_left >= 32 {
            let word = read_slot(state, &calldata_key, offset)?;
            bytes.extend_from_slice(&word.to_be_bytes::<32>());
            bytes_left -= 32;
            offset += 1;
        }
        let word = read_slot(state, &calldata_key, offset)?;
        if bytes_left > 0 {
            let encoded = word.to_be_bytes::<32>();
            bytes.extend_from_slice(&encoded[32 - bytes_left as usize..]);
        }
        Ok(Some(ArbRetryableInfo {
            timeout,
            from,
            to,
            value,
            beneficiary,
            tries,
            data: bytes.into(),
        }))
    }
}

pub trait ArbStateReader: ArbSlotReader {
    fn try_read_root(&self, slot: U256) -> Result<U256, Self::Error> {
        self.read_arbos_storage(ARBOS_STATE_ADDRESS, slot)
    }

    fn read_root(&self, slot: U256) -> Option<U256> {
        self.try_read_root(slot).ok()
    }

    fn try_read_pricing(&self) -> Result<Option<ArbPricing>, Self::Error> {
        let price_per_unit = self.try_read_root(*PRICE_PER_UNIT_SLOT)?;
        let min_base_fee = self.try_read_root(*MIN_BASE_FEE_SLOT)?;
        let brotli_raw = self.try_read_root(*BROTLI_LEVEL_SLOT)?;
        Ok(Some(ArbPricing::from_values(
            price_per_unit,
            min_base_fee,
            brotli_raw,
        )))
    }

    /// Best-effort pricing for callers that tolerate database errors. A zero
    /// L1 price is valid pricing, not an absent value.
    fn read_pricing(&self) -> Option<ArbPricing> {
        self.try_read_pricing().ok().flatten()
    }

    fn arbos_version(&self) -> u64 {
        self.try_arbos_version().unwrap_or_default()
    }

    fn try_arbos_version(&self) -> Result<u64, Self::Error> {
        self.try_read_root(*ARBOS_VERSION_SLOT)
            .map(|value| value.wrapping_to::<u64>())
    }

    fn genesis_block_num(&self) -> U256 {
        self.read_root(*GENESIS_BLOCK_NUM_SLOT).unwrap_or_default()
    }

    fn collect_tips(&self) -> bool {
        self.try_arbos_version()
            .and_then(|version| self.try_collect_tips(version))
            .unwrap_or_default()
    }

    fn try_collect_tips(&self, arbos_version: u64) -> Result<bool, Self::Error> {
        if arbos_version == 9 {
            return Ok(true);
        }
        if arbos_version < 60 {
            return Ok(false);
        }
        self.try_read_root(*COLLECT_TIPS_SLOT)
            .map(|value| !value.is_zero())
    }

    /// Nitro `TxProcessor.IsCalldataPricingIncreaseEnabled`: the EIP-7623
    /// calldata gas floor applies only from ArbOS 40 with the chain-owner
    /// feature flag set (features subspace bit 0, `arbos/features/features.go`).
    fn is_calldata_price_increase_enabled(&self) -> bool {
        self.try_arbos_version()
            .and_then(|version| self.try_is_calldata_price_increase_enabled(version))
            .unwrap_or_default()
    }

    fn try_is_calldata_price_increase_enabled(
        &self,
        arbos_version: u64,
    ) -> Result<bool, Self::Error> {
        if arbos_version < ARBOS_VERSION_INCREASED_CALLDATA_PRICE {
            return Ok(false);
        }
        self.try_read_root(*FEATURES_SLOT).map(|value| value.bit(0))
    }

    /// Next L1 block number recorded in ArbOS `Blockhashes` state
    /// (`arbos/blockhash/blockhash.go`). `None` means a database error.
    fn blockhashes_l1_block_number(&self) -> Option<u64> {
        self.read_root(*BLOCKHASHES_L1_BLOCK_NUMBER_SLOT)
            .map(|value| value.saturating_to::<u64>())
    }

    /// ArbOS-recorded L1 block hash for `number`, kept in a 256-entry ring
    /// buffer at offsets `1 + number % 256`. The BLOCKHASH window check is the
    /// caller's job. `None` means a database error.
    fn l1_block_hash(&self, number: u64) -> Option<B256> {
        self.read_root(slot_at(&*BLOCKHASHES_KEY, 1 + number % 256))
            .map(|value| B256::from(value.to_be_bytes::<32>()))
    }

    fn network_fee_account(&self) -> Option<Address> {
        self.try_network_fee_account().ok()
    }

    fn try_network_fee_account(&self) -> Result<Address, Self::Error> {
        self.try_read_root(*NETWORK_FEE_ACCOUNT_SLOT)
            .map(address_from_word)
    }

    fn paid_l1_gas_price(
        &self,
        tx: &(impl Transaction + PosterGasTx),
        block_base_fee: u64,
    ) -> U256 {
        if self.collect_tips() {
            let price = nitro_message_gas_price(tx, block_base_fee as u128);
            if price != 0 {
                return U256::from(price);
            }
        }
        U256::from(block_base_fee)
    }

    fn current_tx_l1_gas_fee(
        &self,
        tx: &(impl Transaction + PosterGasTx),
        block_base_fee: u64,
    ) -> U256 {
        if block_base_fee == 0 {
            return U256::ZERO;
        }

        let Some(pricing) = self.read_pricing() else {
            return U256::ZERO;
        };

        let paid_gas_price = self.paid_l1_gas_price(tx, block_base_fee);

        pricing.current_tx_l1_fee(tx, paid_gas_price)
    }

    fn current_tx_l1_gas_units(&self, tx: &impl PosterGasTx, block_base_fee: u64) -> u64 {
        if block_base_fee == 0 {
            return 0;
        }

        self.read_pricing()
            .map(|pricing| pricing.current_tx_l1_units(tx))
            .unwrap_or_default()
    }

    fn read_retryable_info(&self, ticket_id: B256) -> Result<Option<ArbRetryableInfo>, String>
    where
        Self::Error: Debug,
    {
        read_retryable_info_from_state(self, ticket_id)
    }
}

impl<T: ArbSlotReader + ?Sized> ArbStateReader for T {}

fn read_retryable_info_from_state<S>(
    state: &S,
    ticket_id: B256,
) -> Result<Option<ArbRetryableInfo>, String>
where
    S: ArbSlotReader + ?Sized,
    S::Error: Debug,
{
    let retryables_key = child_key(&[], RETRYABLE_SUBSPACE);
    let retryable_key = child_key(&retryables_key, ticket_id.as_slice());
    let timeout = read_u64(state, &retryable_key, 5)?;
    if timeout == 0 {
        return Ok(None);
    }

    let windows_left = read_u64(state, &retryable_key, 6)?;
    let timeout = timeout.saturating_add(windows_left.saturating_mul(RETRYABLE_LIFETIME_SECONDS));
    let tries = read_u64(state, &retryable_key, 0)?;
    let from = read_address(state, &retryable_key, 1)?;
    let to = read_address_or_nil(state, &retryable_key, 2)?;
    let value = read_storage(state, &retryable_key, 3)?;
    let beneficiary = read_address(state, &retryable_key, 4)?;
    let calldata_key = child_key(&retryable_key, &[1]);
    let data = read_bytes(state, &calldata_key)?;

    Ok(Some(ArbRetryableInfo {
        timeout,
        from,
        to,
        value,
        beneficiary,
        tries,
        data,
    }))
}

fn read_key<S: ArbSlotReader + ?Sized>(
    state: &S,
    storage_key: &[u8],
    key: [u8; 32],
) -> Result<U256, String>
where
    S::Error: Debug,
{
    state
        .read_arbos_storage(ARBOS_STATE_ADDRESS, slot_for_key(storage_key, key))
        .map_err(|err| format!("{err:?}"))
}

fn read_storage<S: ArbSlotReader + ?Sized>(
    state: &S,
    storage_key: &[u8],
    offset: u64,
) -> Result<U256, String>
where
    S::Error: Debug,
{
    read_key(state, storage_key, U256::from(offset).to_be_bytes())
}

fn read_u64<S: ArbSlotReader + ?Sized>(
    state: &S,
    storage_key: &[u8],
    offset: u64,
) -> Result<u64, String>
where
    S::Error: Debug,
{
    Ok(read_storage(state, storage_key, offset)?.wrapping_to::<u64>())
}

fn read_address<S: ArbSlotReader + ?Sized>(
    state: &S,
    storage_key: &[u8],
    offset: u64,
) -> Result<Address, String>
where
    S::Error: Debug,
{
    Ok(address_from_word(read_storage(state, storage_key, offset)?))
}

fn read_address_or_nil<S: ArbSlotReader + ?Sized>(
    state: &S,
    storage_key: &[u8],
    offset: u64,
) -> Result<Option<Address>, String>
where
    S::Error: Debug,
{
    let value = read_storage(state, storage_key, offset)?;
    if value == (U256::from(1u8) << 255) {
        return Ok(None);
    }
    Ok(Some(address_from_word(value)))
}

fn read_bytes<S: ArbSlotReader + ?Sized>(state: &S, storage_key: &[u8]) -> Result<Bytes, String>
where
    S::Error: Debug,
{
    let size = read_u64(state, storage_key, 0)?;
    if size > MAX_RETRYABLE_CALLDATA_SIZE {
        return Err(format!(
            "retryable calldata size {size} exceeds maximum {MAX_RETRYABLE_CALLDATA_SIZE}"
        ));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    let mut bytes_left = size;
    let mut offset = 1;

    while bytes_left >= 32 {
        let word = read_storage(state, storage_key, offset)?;
        bytes.extend_from_slice(&word.to_be_bytes::<32>());
        bytes_left -= 32;
        offset += 1;
    }

    let word = read_storage(state, storage_key, offset)?;
    if bytes_left > 0 {
        let encoded = word.to_be_bytes::<32>();
        bytes.extend_from_slice(&encoded[32 - bytes_left as usize..]);
    }

    Ok(bytes.into())
}

fn address_from_word(word: U256) -> Address {
    let bytes = word.to_be_bytes::<32>();
    Address::from_slice(&bytes[12..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    struct ExpectedDbError;

    impl core::fmt::Display for ExpectedDbError {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("expected database error")
        }
    }

    impl std::error::Error for ExpectedDbError {}
    impl revm::database_interface::DBErrorMarker for ExpectedDbError {}

    struct FailingStorageDb;

    impl Database for FailingStorageDb {
        type Error = ExpectedDbError;

        fn basic(&mut self, _: Address) -> Result<Option<revm::state::AccountInfo>, Self::Error> {
            unreachable!("block number helper must only read storage")
        }

        fn code_by_hash(&mut self, _: B256) -> Result<revm::bytecode::Bytecode, Self::Error> {
            unreachable!("block number helper must only read storage")
        }

        fn storage(&mut self, address: Address, slot: U256) -> Result<U256, Self::Error> {
            assert_eq!(address, ARBOS_STATE_ADDRESS);
            assert_eq!(slot, *BLOCKHASHES_L1_BLOCK_NUMBER_SLOT);
            Err(ExpectedDbError)
        }

        fn block_hash(&mut self, _: u64) -> Result<B256, Self::Error> {
            unreachable!("block number helper must only read storage")
        }
    }

    /// Slots derived here must equal the values read live off the writer
    /// (kava-1, 2026-05-29; see design-doc appendix). These vectors also pin the
    /// subspace ids / offsets for Robinhood's ArbOS version.
    #[test]
    fn slot_derivation_matches_live_vectors() {
        let expect = |hex: &str| U256::from_str_radix(hex, 16).unwrap();
        assert_eq!(
            *PRICE_PER_UNIT_SLOT,
            expect("a9f6f085d78d1d37c5819e5c16c9e03198bd14e08cd1f6f8191bc6207b9e9707"),
            "pricePerUnit slot (L1Pricing subspace, offset 7)"
        );
        assert_eq!(
            *MIN_BASE_FEE_SLOT,
            expect("e54de2a4cdacc0a0059d2b6e16348103df8c4aff409c31e40ec73d11926c8203"),
            "minBaseFeeWei slot (L2Pricing subspace, offset 3)"
        );
        assert_eq!(
            *BROTLI_LEVEL_SLOT,
            expect("15fed0451499512d95f3ec5a41c878b9de55f21878b5b4e190d4667ec709b407"),
            "brotliCompressionLevel slot (root, offset 7)"
        );
    }

    /// The low byte of the offset is carried into the slot verbatim.
    #[test]
    fn slot_keeps_offset_low_byte() {
        let slot = slot_at(&[], 7);
        assert_eq!((slot & U256::from(0xff)).to::<u64>(), 7);
    }

    #[test]
    fn zero_price_preserves_pricing_in_both_readers() {
        use revm::database::{in_memory_db::CacheDB, EmptyDB};

        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_storage(ARBOS_STATE_ADDRESS, *MIN_BASE_FEE_SLOT, U256::from(100))
            .unwrap();
        db.insert_account_storage(ARBOS_STATE_ADDRESS, *BROTLI_LEVEL_SLOT, U256::from(6))
            .unwrap();

        let readonly = db.try_read_pricing().unwrap().expect("zero price is valid");
        let mutable = ArbPricing::read_from_db(&mut db)
            .unwrap()
            .expect("zero price is valid");
        for pricing in [readonly, mutable] {
            assert_eq!(pricing.price_per_unit, U256::ZERO);
            assert_eq!(pricing.min_base_fee, U256::from(100));
            assert_eq!(pricing.brotli_level, 6);
        }
    }

    /// Live vector: hood (Robinhood, ArbOS 61) writer at block 0x59b600 holds
    /// 0x1851b6c in this slot (2026-07-10), matching the NUMBER opcode value
    /// observed via eth_call on the same block.
    #[test]
    fn blockhashes_slot_matches_live_vector() {
        assert_eq!(
            *BLOCKHASHES_L1_BLOCK_NUMBER_SLOT,
            U256::from_str_radix(
                "3c79da47f96b0f39664f73c0a1f350580be90742947dddfa21ba64d578dfe600",
                16
            )
            .unwrap(),
            "blockhashes l1BlockNumber slot (Blockhashes subspace, offset 0)"
        );
    }

    #[test]
    fn blockhashes_l1_block_number_preserves_database_error() {
        assert_eq!(
            read_blockhashes_l1_block_number(&mut FailingStorageDb),
            Err(ExpectedDbError)
        );
    }

    #[test]
    fn reads_blockhashes_and_calldata_price_feature() {
        use revm::database::{in_memory_db::CacheDB, EmptyDB};

        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&[], ARBOS_VERSION_OFFSET),
            U256::from(40),
        )
        .unwrap();
        db.insert_account_storage(ARBOS_STATE_ADDRESS, *FEATURES_SLOT, U256::ONE)
            .unwrap();
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            *BLOCKHASHES_L1_BLOCK_NUMBER_SLOT,
            U256::from(1_000u64),
        )
        .unwrap();
        let hash = B256::repeat_byte(0xab);
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&*BLOCKHASHES_KEY, 1 + 999 % 256),
            U256::from_be_bytes(hash.0),
        )
        .unwrap();

        assert!(db.is_calldata_price_increase_enabled());
        assert_eq!(db.blockhashes_l1_block_number(), Some(1_000));
        assert_eq!(read_blockhashes_l1_block_number(&mut db), Ok(1_000));
        assert_eq!(db.l1_block_hash(999), Some(hash));
    }

    #[test]
    fn read_only_u64_slots_wrap_high_bits_instead_of_panicking() {
        use revm::database::{in_memory_db::CacheDB, EmptyDB};

        let mut db = CacheDB::new(EmptyDB::default());
        let high_value = (U256::ONE << 200) | U256::from(42);
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&[], ARBOS_VERSION_OFFSET),
            high_value,
        )
        .unwrap();
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&*BLOCKHASHES_KEY, 6),
            high_value,
        )
        .unwrap();

        assert_eq!(db.arbos_version(), 42);
        assert_eq!(read_u64(&db, &*BLOCKHASHES_KEY, 6), Ok(42));
    }

    /// Nitro gates the feature on ArbOS 40 as well as the flag bit.
    #[test]
    fn calldata_price_feature_requires_version_and_flag() {
        use revm::database::{in_memory_db::CacheDB, EmptyDB};

        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_storage(ARBOS_STATE_ADDRESS, *FEATURES_SLOT, U256::ONE)
            .unwrap();
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&[], ARBOS_VERSION_OFFSET),
            U256::from(39),
        )
        .unwrap();
        assert!(!db.is_calldata_price_increase_enabled());

        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&[], ARBOS_VERSION_OFFSET),
            U256::from(40),
        )
        .unwrap();
        db.insert_account_storage(ARBOS_STATE_ADDRESS, *FEATURES_SLOT, U256::from(2u64))
            .unwrap();
        assert!(
            !db.is_calldata_price_increase_enabled(),
            "bit 0 is the increasedCalldata feature; other bits must not enable it"
        );
    }

    #[test]
    fn oversized_retryable_calldata_is_rejected_before_loading_words() {
        use revm::database::{in_memory_db::CacheDB, EmptyDB};

        let mut db = CacheDB::new(EmptyDB::default());
        let calldata_key = child_key(&[], &[0x42]);
        db.insert_account_storage(
            ARBOS_STATE_ADDRESS,
            slot_at(&calldata_key, 0),
            U256::from(MAX_RETRYABLE_CALLDATA_SIZE + 1),
        )
        .unwrap();

        let error = read_bytes(&db, &calldata_key).expect_err("oversized calldata must fail");
        assert!(error.contains("exceeds maximum"));
    }
}
