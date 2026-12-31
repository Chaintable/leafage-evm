use alloy::primitives::{keccak256, B256};
use auto_impl::auto_impl;
use leafage_evm_types::{
    AccountInfo, Address, BlockId, BlockInfo, BlockStorageDiff, Bytecode, Bytes, NewAccount, H256,
    U256,
};
use revm::database_interface::DBErrorMarker;
use revm::DatabaseRef;
use std::cell::Cell;
use std::fmt::Debug;
use std::sync::Arc;

/// The account and code types an EVM reads the state as. The in-memory
/// layers cache these, so each EVM gets its own types without conversion.
pub trait StateTypes: Clone + Debug + Send + Sync + 'static {
    type Account: Clone + Debug + Send + Sync + 'static;
    type Code: Clone + Debug + Default + Send + Sync + 'static;
    fn account(account: NewAccount) -> Self::Account;
    fn code(code: Bytes) -> Self::Code;
    fn raw_code(code: &Self::Code) -> Bytes;
    fn account_code_hash(account: &Self::Account) -> H256;
    fn cache_code(code_hash: H256, code: Self::Code) -> bool;
    fn code_cache_len() -> usize;
}

/// revm's [`AccountInfo`] and analyzed [`Bytecode`].
#[derive(Clone, Copy, Debug, Default)]
pub struct RevmState;

impl StateTypes for RevmState {
    type Account = AccountInfo;
    type Code = Bytecode;

    fn account(account: NewAccount) -> AccountInfo {
        account.into()
    }

    fn code(code: Bytes) -> Bytecode {
        Bytecode::new_raw(code.0.into())
    }

    fn raw_code(code: &Bytecode) -> Bytes {
        code.original_bytes()
    }

    fn account_code_hash(account: &AccountInfo) -> H256 {
        account.code_hash.0.into()
    }

    fn cache_code(code_hash: H256, code: Bytecode) -> bool {
        crate::db::REVM_CODE_CACHE.insert(code_hash, code)
    }

    fn code_cache_len() -> usize {
        crate::db::REVM_CODE_CACHE.len()
    }
}

/// evm2's [`evm2::AccountInfo`] and [`evm2::bytecode::Bytecode`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Evm2State;

impl StateTypes for Evm2State {
    type Account = evm2::AccountInfo;
    type Code = evm2::bytecode::Bytecode;

    fn account(account: NewAccount) -> evm2::AccountInfo {
        evm2::AccountInfo::new(account.balance, account.nonce, account.code_hash, None)
    }

    fn code(code: Bytes) -> evm2::bytecode::Bytecode {
        evm2::bytecode::Bytecode::from_stored(code)
    }

    fn raw_code(code: &evm2::bytecode::Bytecode) -> Bytes {
        code.original_bytes()
    }

    fn account_code_hash(account: &evm2::AccountInfo) -> H256 {
        account.code_hash.0.into()
    }

    fn cache_code(code_hash: H256, code: evm2::bytecode::Bytecode) -> bool {
        crate::db::EVM2_CODE_CACHE.insert(code_hash, code)
    }

    fn code_cache_len() -> usize {
        crate::db::EVM2_CODE_CACHE.len()
    }
}

/// [`StateDB`] is a trait that provides access to the state of the EVM at a specific block height.
#[auto_impl(&, Box, Arc)]
pub trait StateDB<T: StateTypes = RevmState> {
    type Error: std::error::Error + DBErrorMarker + Send + Sync + 'static;
    /// Get basic account information.
    fn basic(&self, address: H256) -> Result<Option<T::Account>, Self::Error>;
    /// Get account code by its hash
    fn code_by_hash(&self, code_hash: H256) -> Result<T::Code, Self::Error>;
    /// Get storage value of address at index.
    fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error>;
    // History related
    fn block_hash(&self, number: u64) -> Result<H256, Self::Error>;

    /// Batched [`StateDB::basic`]: one result per input, same order.
    /// The scalar default keeps every implementation correct; backends
    /// that can serve point reads in one storage round trip override it.
    fn basic_many(&self, addresses: &[H256]) -> Result<Vec<Option<T::Account>>, Self::Error> {
        addresses
            .iter()
            .map(|address| self.basic(*address))
            .collect()
    }

    /// Batched [`StateDB::code_by_hash`]: one result per input, same order.
    fn code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<T::Code>, Self::Error> {
        code_hashes
            .iter()
            .map(|hash| self.code_by_hash(*hash))
            .collect()
    }

    /// Raw contract code bytes without EVM jumpdest analysis, for RPC queries
    /// (`eth_getCode`, `getAddressCode`, `blockx_stateReadBatch`) that only
    /// return raw bytecode.
    fn raw_code_by_hash(&self, code_hash: H256) -> Result<Bytes, Self::Error> {
        Ok(T::raw_code(&self.code_by_hash(code_hash)?))
    }

    /// Batched [`StateDB::raw_code_by_hash`]: one result per input, same order.
    fn raw_code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, Self::Error> {
        Ok(self
            .code_by_hash_many(code_hashes)?
            .iter()
            .map(T::raw_code)
            .collect())
    }

    /// Batched [`StateDB::storage`] over `(address, index)` pairs: one
    /// result per input, same order.
    fn storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Self::Error> {
        keys.iter()
            .map(|(address, index)| self.storage(*address, *index))
            .collect()
    }

    /// Whether eager batched prefetch is recommended for this backend.
    /// Explicit `*_many` calls may still batch when this is false;
    /// correctness never depends on this performance hint.
    fn supports_batched_reads(&self) -> bool {
        false
    }

    /// The slots of `address` holding a non-zero value, with the value, or
    /// `None` if the backend cannot list them.
    fn storage_slots(&self, _address: H256) -> Result<Option<Vec<(H256, U256)>>, Self::Error> {
        Ok(None)
    }
}

/// [`BlockContext`] is a trait that provides access to the block information at a specific block height.
#[auto_impl(&, Box, Arc)]
pub trait BlockContext {
    type Error: std::error::Error + Send + Sync + 'static;
    // Block ctx related
    fn block_info(&self) -> Result<BlockInfo, Self::Error> {
        Ok(self.block_info_arc()?.as_ref().clone())
    }

    fn block_info_arc(&self) -> Result<Arc<BlockInfo>, Self::Error> {
        Ok(Arc::new(self.block_info()?))
    }

    fn state_diff(&self) -> Result<BlockStorageDiff, Self::Error> {
        Ok(self.state_diff_arc()?.as_ref().clone())
    }

    fn state_diff_arc(&self) -> Result<Arc<BlockStorageDiff>, Self::Error> {
        Ok(Arc::new(self.state_diff()?))
    }
}

#[derive(Clone, Debug)]
pub struct TxContext {
    pub block_hash: H256,
    pub block_number: u64,
    pub transaction_index: u64,
    pub transaction_hash: H256,
}

/// [`BlockIndex`] is a trait that provides access to the block information at a specific block height.
#[auto_impl(&, Box, Arc)]
pub trait BlockIndex {
    type Error: std::error::Error + Send + Sync + 'static;

    fn get_block_by_id(&self, block_id: BlockId) -> Result<Option<BlockInfo>, Self::Error> {
        self.get_block_by_id_arc(block_id)
            .map(|b| b.map(|b| b.as_ref().clone()))
    }

    fn get_block_by_id_arc(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Arc<BlockInfo>>, Self::Error> {
        self.get_block_by_id(block_id)
            .map(|b| b.map(|b| Arc::new(b)))
    }
}

/// [`EvmStorageWrapper`] is a wrapper for [`StateDB`] to implement [`DatabaseRef`].
#[derive(Clone, Debug)]
pub struct EvmStorageWrapper<T> {
    pub db: T,
    pub ovm_address: Option<H256>,
    pub normalize_state_key: bool,
    pub zksync: bool,
}

impl<T> EvmStorageWrapper<T> {
    pub fn new(db: T) -> Self {
        Self {
            db,
            ovm_address: None,
            normalize_state_key: false,
            zksync: false,
        }
    }

    pub fn new_with_cfg(
        db: T,
        ovm_address: Option<H256>,
        normalize_state_key: bool,
        zksync: bool,
    ) -> Self {
        Self {
            db,
            ovm_address,
            normalize_state_key,
            zksync,
        }
    }
}

pub const ERA_BASE_TOKEN_ADDRESS: Address = Address::new([
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x0a,
]);
pub const ERA_NONCE_HOLDER_ADDRESS: Address = Address::new([
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x03,
]);
pub const ERA_ACCOUNT_CODE_ADDRESS: Address = Address::new([
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80, 0x02,
]);

/// Computes the storage slot key for an account's ETH balance in L2BaseToken (0x800a).
/// Formula: keccak256([12 zero bytes, 20 bytes address, 32 zero bytes])
pub fn get_era_balance_key(address: Address) -> B256 {
    let mut bytes = [0u8; 64];
    bytes[12..32].copy_from_slice(address.as_slice());
    keccak256(&bytes)
}

/// Computes the storage slot key for an account's nonce in NonceHolder (0x8003).
/// Formula: keccak256([12 zero bytes, 20 bytes address, 32 zero bytes])
pub fn get_era_nonce_key(address: Address) -> B256 {
    let mut bytes = [0u8; 64];
    bytes[12..32].copy_from_slice(address.as_slice());
    keccak256(&bytes)
}

/// Computes the storage slot key for an account's code hash in AccountCodeStorage (0x8002).
/// Formula: [12 zero bytes, 20 bytes address]
pub fn get_era_code_key(address: Address) -> B256 {
    let mut bytes = [0u8; 32];
    bytes[12..32].copy_from_slice(address.as_slice());
    B256::from(bytes)
}

/// `keccak256(address)`, the state key of an account. Reads that miss the
/// request cache tend to come in runs on one contract (its slots), so the
/// thread remembers the last address hashed.
#[inline]
fn hash_address(address: &Address) -> B256 {
    thread_local! {
        static LAST: Cell<Option<(Address, B256)>> = const { Cell::new(None) };
    }
    LAST.with(|last| {
        if let Some((cached, hash)) = last.get() {
            if cached == *address {
                return hash;
            }
        }
        let hash = keccak256(address.as_slice());
        last.set(Some((*address, hash)));
        hash
    })
}

impl<T: StateDB> DatabaseRef for EvmStorageWrapper<T> {
    type Error = T::Error;
    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        let account = self.db.basic(hash_address(&address))?;
        if let Some(ovm_address) = self.ovm_address {
            let balance = self
                .db
                .storage(ovm_address, keccak256(get_ovm_balance_key(address)))?;

            if let Some(mut account) = account {
                account.balance = balance;
                return Ok(Some(account));
            }

            if balance != U256::ZERO {
                let mut account = AccountInfo::default();
                account.balance = balance;
                return Ok(Some(account));
            }
        }
        if self.zksync {
            let balance_slot = get_era_balance_key(address);
            let balance = self.db.storage(
                hash_address(&ERA_BASE_TOKEN_ADDRESS),
                keccak256(balance_slot.as_slice()),
            )?;

            let nonce_slot = get_era_nonce_key(address);
            let raw_nonce = self.db.storage(
                hash_address(&ERA_NONCE_HOLDER_ADDRESS),
                keccak256(nonce_slot.as_slice()),
            )?;
            let nonce = (raw_nonce & U256::from(u128::MAX)).to::<u64>();

            let code_slot = get_era_code_key(address);
            let code_hash_val = self.db.storage(
                hash_address(&ERA_ACCOUNT_CODE_ADDRESS),
                keccak256(code_slot.as_slice()),
            )?;
            let code_hash = B256::from(code_hash_val.to_be_bytes());

            let mut code = None;
            if !code_hash.is_zero() {
                code = self.code_by_hash_ref(code_hash).ok();
            }

            if balance != U256::ZERO || nonce != 0 || !code_hash.is_zero() {
                return Ok(Some(AccountInfo {
                    balance,
                    nonce,
                    code_hash,
                    code,
                    account_id: Default::default(),
                }));
            }
        }
        Ok(account)
    }
    fn code_by_hash_ref(&self, code_hash: H256) -> Result<Bytecode, Self::Error> {
        self.db.code_by_hash(code_hash.0.into())
    }
    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        let address = hash_address(&address);
        let index = keccak256::<[u8; 32]>(if self.normalize_state_key {
            to_normalize_state_key(index)
        } else {
            index.to_be_bytes()
        });

        self.db
            .storage(address.into(), index.into())
            .map(|n| n.into())
    }
    fn block_hash_ref(&self, number: u64) -> Result<H256, Self::Error> {
        self.db.block_hash(number).map(|h| h.0.into())
    }
}

/// The evm2 reads, with the OVM balance and zkSync account rules of the
/// revm reads above.
impl<T: StateDB<Evm2State>> evm2::evm::DatabaseRef for EvmStorageWrapper<T> {
    type Error = T::Error;

    fn get_account(&self, address: &Address) -> Result<Option<evm2::AccountInfo>, Self::Error> {
        let account = self.db.basic(hash_address(address))?;
        if let Some(ovm_address) = self.ovm_address {
            let balance = self
                .db
                .storage(ovm_address, keccak256(get_ovm_balance_key(*address)))?;

            if let Some(mut account) = account {
                account.balance = balance;
                return Ok(Some(account));
            }

            if balance != U256::ZERO {
                let mut account = evm2::AccountInfo::empty();
                account.balance = balance;
                return Ok(Some(account));
            }
        }
        if self.zksync {
            let balance_slot = get_era_balance_key(*address);
            let balance = self.db.storage(
                hash_address(&ERA_BASE_TOKEN_ADDRESS),
                keccak256(balance_slot.as_slice()),
            )?;

            let nonce_slot = get_era_nonce_key(*address);
            let raw_nonce = self.db.storage(
                hash_address(&ERA_NONCE_HOLDER_ADDRESS),
                keccak256(nonce_slot.as_slice()),
            )?;
            let nonce = (raw_nonce & U256::from(u128::MAX)).to::<u64>();

            let code_slot = get_era_code_key(*address);
            let code_hash_val = self.db.storage(
                hash_address(&ERA_ACCOUNT_CODE_ADDRESS),
                keccak256(code_slot.as_slice()),
            )?;
            let code_hash = B256::from(code_hash_val.to_be_bytes());

            let mut code = None;
            if !code_hash.is_zero() {
                code = self.db.code_by_hash(code_hash).ok();
            }

            if balance != U256::ZERO || nonce != 0 || !code_hash.is_zero() {
                return Ok(Some(evm2::AccountInfo::new(
                    balance, nonce, code_hash, code,
                )));
            }
        }
        Ok(account)
    }

    fn get_code_by_hash(&self, code_hash: &H256) -> Result<evm2::bytecode::Bytecode, Self::Error> {
        self.db.code_by_hash(*code_hash)
    }

    fn get_storage(&self, address: &Address, index: &U256) -> Result<U256, Self::Error> {
        let index = keccak256::<[u8; 32]>(if self.normalize_state_key {
            to_normalize_state_key(*index)
        } else {
            index.to_be_bytes()
        });
        self.db.storage(hash_address(address), index)
    }

    fn get_block_hash(&self, number: &U256) -> Result<H256, Self::Error> {
        // Numbers past u64 have no block.
        match u64::try_from(*number) {
            Ok(number) => self.db.block_hash(number),
            Err(_) => Ok(H256::ZERO),
        }
    }
}

impl<T: StateDB> EvmStorageWrapper<T> {
    /// The slots of `address` holding a non-zero value, hashed keys with
    /// the value, as [`StateDB::storage_slots`]; `None` also when the keys
    /// are normalized, since they would not hash back from the slot index.
    pub fn storage_slots_ref(
        &self,
        address: Address,
    ) -> Result<Option<Vec<(H256, U256)>>, T::Error> {
        if self.normalize_state_key {
            return Ok(None);
        }
        self.db.storage_slots(keccak256(address.as_slice()))
    }

    /// Batched [`DatabaseRef::basic_ref`]: one result per input, same
    /// order. On OVM-configured chains every account read needs an extra
    /// balance-slot read whose key derivation bypasses
    /// normalize-state-key, so the batch falls back to the scalar path
    /// there to keep that special case in exactly one place.
    pub fn basic_many_ref(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Option<AccountInfo>>, T::Error> {
        if self.ovm_address.is_some() || self.zksync {
            return addresses
                .iter()
                .map(|address| self.basic_ref(*address))
                .collect();
        }
        let hashed: Vec<H256> = addresses
            .iter()
            .map(|address| keccak256(address.as_slice()))
            .collect();
        self.db.basic_many(&hashed)
    }

    /// Batched [`DatabaseRef::storage_ref`] over `(address, index)`
    /// pairs: one result per input, same order. Applies the same
    /// address keccak and normalize-state-key rules as the scalar path,
    /// reusing recent address hashes across multi-slot and interleaved
    /// multi-contract batches.
    pub fn storage_many_ref(&self, keys: &[(Address, U256)]) -> Result<Vec<U256>, T::Error> {
        let mut ring = [(Address::ZERO, B256::ZERO); 4];
        let mut ring_len = 0usize;
        let mut ring_pos = 0usize;
        let mut slot_ring = [(U256::ZERO, B256::ZERO); 2];
        let mut slot_ring_len = 0usize;
        let mut slot_ring_pos = 0usize;
        let hashed: Vec<(H256, H256)> = keys
            .iter()
            .map(|(address, index)| {
                let addr_hash = ring[..ring_len]
                    .iter()
                    .find_map(|(cached, hash)| (*cached == *address).then_some(*hash))
                    .unwrap_or_else(|| {
                        let hash = keccak256(address.as_slice());
                        ring[ring_pos] = (*address, hash);
                        ring_pos = (ring_pos + 1) & 3;
                        ring_len = (ring_len + 1).min(4);
                        hash
                    });
                let slot_hash = slot_ring[..slot_ring_len]
                    .iter()
                    .find_map(|(cached, hash)| (*cached == *index).then_some(*hash))
                    .unwrap_or_else(|| {
                        let hash = keccak256::<[u8; 32]>(if self.normalize_state_key {
                            to_normalize_state_key(*index)
                        } else {
                            index.to_be_bytes()
                        });
                        slot_ring[slot_ring_pos] = (*index, hash);
                        slot_ring_pos = (slot_ring_pos + 1) & 1;
                        slot_ring_len = (slot_ring_len + 1).min(2);
                        hash
                    });
                (addr_hash, slot_hash)
            })
            .collect();
        self.db.storage_many(&hashed)
    }

    /// Batched [`DatabaseRef::code_by_hash_ref`]: one result per input,
    /// same order.
    pub fn code_by_hash_many_ref(&self, code_hashes: &[H256]) -> Result<Vec<Bytecode>, T::Error> {
        self.db.code_by_hash_many(code_hashes)
    }

    /// Raw contract code bytes by code hash without jumpdest analysis.
    pub fn raw_code_by_hash_ref(&self, code_hash: H256) -> Result<Bytes, T::Error> {
        self.db.raw_code_by_hash(code_hash)
    }

    /// Batched [`Self::raw_code_by_hash_ref`]: one result per input, same order.
    pub fn raw_code_by_hash_many_ref(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, T::Error> {
        self.db.raw_code_by_hash_many(code_hashes)
    }

    /// Whether eager batched prefetch is recommended: the backend must
    /// opt in, and OVM balance overrides must not force scalar account reads.
    pub fn supports_batched_reads(&self) -> bool {
        self.ovm_address.is_none() && !self.zksync && self.db.supports_batched_reads()
    }
}

/// The batched evm2 reads, with the same keys as the scalar ones.
impl<T: StateDB<Evm2State>> EvmStorageWrapper<T> {
    pub fn get_accounts(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Option<evm2::AccountInfo>>, T::Error> {
        // The OVM and zkSync rules read extra slots per account, so those
        // chains take the scalar path, as `basic_many_ref` does.
        if self.ovm_address.is_some() || self.zksync {
            return addresses
                .iter()
                .map(|address| evm2::evm::DatabaseRef::get_account(self, address))
                .collect();
        }
        let hashed: Vec<H256> = addresses.iter().map(hash_address).collect();
        self.db.basic_many(&hashed)
    }

    pub fn get_storages(&self, keys: &[(Address, U256)]) -> Result<Vec<U256>, T::Error> {
        let hashed: Vec<(H256, H256)> = keys
            .iter()
            .map(|(address, index)| {
                let index = keccak256::<[u8; 32]>(if self.normalize_state_key {
                    to_normalize_state_key(*index)
                } else {
                    index.to_be_bytes()
                });
                (hash_address(address), index)
            })
            .collect();
        self.db.storage_many(&hashed)
    }

    pub fn get_codes_by_hash(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<evm2::bytecode::Bytecode>, T::Error> {
        self.db.code_by_hash_many(code_hashes)
    }
}

/// NormalizeStateKey ANDs the 0th bit of the first byte in `key`,
/// which ensures this bit will be 0 and all other bits are left the same.
/// This partitions normal state storage from multicoin storage.
pub fn to_normalize_state_key(index: U256) -> [u8; 32] {
    let mut res = index.to_be_bytes();
    res[0] &= 0xfe;
    res
}

/// Calculates the OVM storage key for a balance, replicating the logic
/// from the Go function `GetOVMBalanceKey`.
///
/// In the EVM, the storage address for a mapping entry `mapping(key => value)`
/// located at storage slot `p` is computed as `keccak256(padded_key . padded_p)`.
/// This function assumes the storage slot `p` is 0.
///
/// # Arguments
///
/// * `addr` - The H160 (20-byte) address for which to find the balance key.
///
/// # Returns
///
/// * An H256 (32-byte) hash representing the storage key.
pub fn get_ovm_balance_key(addr: Address) -> H256 {
    // 1. Prepare the address. The `key` in the mapping is the user's address.
    //    It must be left-padded with zeros to a full 32 bytes.
    let mut padded_addr = [0u8; 32];
    padded_addr[12..].copy_from_slice(addr.as_slice());

    // 2. Prepare the storage slot position. The Go function uses `common.Big0`,
    //    which is a big integer of value 0. When padded to 32 bytes, this is
    //    simply 32 zero bytes.
    let position_slot = [0u8; 32];

    // 3. Concatenate the padded address and the position slot into a single
    //    64-byte array. The `keccak256` function expects a single byte slice.
    let mut concatenated_data = [0u8; 64];
    concatenated_data[..32].copy_from_slice(&padded_addr);
    concatenated_data[32..].copy_from_slice(&position_slot);

    // 4. Compute the Keccak-256 hash of the concatenated data. This function
    //    returns an alloy_primitives::B256 type.
    keccak256(&concatenated_data)
}

/// [`EvmStorageRead`] is a trait that provides specific [`StateDB`] at specific block height.
#[auto_impl(&, Box, Arc)]
pub trait EvmStorageRead<T: StateTypes = RevmState> {
    type Error: std::error::Error + Send + Sync + 'static;
    type StateDB: StateDB<T>
        + BlockContext<Error = <Self::StateDB as StateDB<T>>::Error>
        + Send
        + Sync
        + Clone
        + Debug
        + 'static;
    fn state_at(&self, block_arg: BlockId) -> Result<Option<Self::StateDB>, Self::Error>;
}

/// [`EvmStorageWrite`] is a trait that provides write access to the undering storage.
#[auto_impl(&, Box, Arc)]
pub trait EvmStorageWrite {
    type Error: std::error::Error + Send + Sync + 'static;
    fn update_block(
        &self,
        block_info: BlockInfo,
        block_diff: BlockStorageDiff,
    ) -> Result<(), Self::Error>;

    /// Apply a block whose diff is already behind an [`Arc`], avoiding a deep
    /// clone when committing a shared diff layer to the underlying store.
    fn update_block_arc(
        &self,
        block_info: BlockInfo,
        block_diff: Arc<BlockStorageDiff>,
    ) -> Result<(), Self::Error> {
        match Arc::try_unwrap(block_diff) {
            Ok(diff) => self.update_block(block_info, diff),
            Err(diff) => self.update_block(block_info, (*diff).clone()),
        }
    }

    fn last_committed_block(&self) -> Result<Option<BlockInfo>, Self::Error>;

    /// Whether `hash` is a block that [`Self::update_block`] takes as a
    /// parent, or again without effect. An implementation that cannot tell
    /// says `true` and leaves it to `update_block`.
    fn has_block(&self, _hash: H256) -> bool {
        true
    }

    /// Record that `code_hash` belongs to this database and is now resident in
    /// the process-wide analyzed bytecode cache.
    fn mark_code_analyzed(&self, _code_hash: H256) {}
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::str::FromStr;

    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("mock error")]
    struct MockErr;
    impl DBErrorMarker for MockErr {}

    /// Records every key reaching the underlying [`StateDB`], so the
    /// tests can assert the batched wrappers derive exactly the same
    /// keys as the scalar `DatabaseRef` methods.
    #[derive(Debug, Default)]
    struct RecordingDB {
        basic_keys: RefCell<Vec<H256>>,
        storage_keys: RefCell<Vec<(H256, H256)>>,
    }

    impl StateDB for RecordingDB {
        type Error = MockErr;
        fn basic(&self, address: H256) -> Result<Option<AccountInfo>, MockErr> {
            self.basic_keys.borrow_mut().push(address);
            let mut info = AccountInfo::default();
            info.nonce = 7;
            Ok(Some(info))
        }
        fn code_by_hash(&self, _code_hash: H256) -> Result<Bytecode, MockErr> {
            Ok(Bytecode::default())
        }
        fn storage(&self, address: H256, index: H256) -> Result<U256, MockErr> {
            self.storage_keys.borrow_mut().push((address, index));
            Ok(U256::from(42u64))
        }
        fn block_hash(&self, _number: u64) -> Result<H256, MockErr> {
            Ok(H256::ZERO)
        }
    }

    impl StateDB<Evm2State> for RecordingDB {
        type Error = MockErr;
        fn basic(&self, address: H256) -> Result<Option<evm2::AccountInfo>, MockErr> {
            self.basic_keys.borrow_mut().push(address);
            let mut info = evm2::AccountInfo::empty();
            info.nonce = 7;
            Ok(Some(info))
        }
        fn code_by_hash(&self, _code_hash: H256) -> Result<evm2::bytecode::Bytecode, MockErr> {
            Ok(evm2::bytecode::Bytecode::default())
        }
        fn storage(&self, address: H256, index: H256) -> Result<U256, MockErr> {
            self.storage_keys.borrow_mut().push((address, index));
            Ok(U256::from(42u64))
        }
        fn block_hash(&self, _number: u64) -> Result<H256, MockErr> {
            Ok(H256::ZERO)
        }
    }

    #[test]
    fn batched_wrapper_reads_derive_same_keys_as_scalar() {
        for normalize in [false, true] {
            let wrapper = EvmStorageWrapper {
                db: RecordingDB::default(),
                ovm_address: None,
                normalize_state_key: normalize,
                zksync: false,
            };
            let address = Address::repeat_byte(0x11);
            let index = U256::from(0x8000_0001u64) << 248usize;

            let scalar = wrapper.storage_ref(address, index).unwrap();
            let batched = wrapper.storage_many_ref(&[(address, index)]).unwrap();
            assert_eq!(batched, vec![scalar]);
            let keys = wrapper.db.storage_keys.borrow();
            assert_eq!(keys[0], keys[1], "normalize={normalize}");

            let scalar = wrapper.basic_ref(address).unwrap();
            let batched = wrapper.basic_many_ref(&[address]).unwrap();
            assert_eq!(batched, vec![scalar]);
            let keys = wrapper.db.basic_keys.borrow();
            assert_eq!(keys[0], keys[1]);
        }
    }

    /// OVM chains fall back to the scalar path so the balance-slot
    /// override (whose key derivation skips normalize-state-key) stays
    /// in one place.
    #[test]
    fn batched_basic_keeps_ovm_balance_override() {
        let ovm_address = H256::repeat_byte(0x42);
        let wrapper = EvmStorageWrapper {
            db: RecordingDB::default(),
            ovm_address: Some(ovm_address),
            normalize_state_key: true,
            zksync: false,
        };
        let address = Address::repeat_byte(0x11);

        let batched = wrapper.basic_many_ref(&[address]).unwrap();
        let account = batched[0].as_ref().unwrap();
        // Balance overridden from the OVM storage slot, nonce untouched.
        assert_eq!(account.balance, U256::from(42u64));
        assert_eq!(account.nonce, 7);
        // The balance slot is keyed by the raw (non-normalized) OVM key.
        let keys = wrapper.db.storage_keys.borrow();
        assert_eq!(
            keys[0],
            (ovm_address, keccak256(get_ovm_balance_key(address)).into())
        );
    }

    #[test]
    fn evm2_batched_wrapper_reads_derive_same_keys_as_scalar() {
        use evm2::evm::DatabaseRef as _;
        for normalize in [false, true] {
            let wrapper = EvmStorageWrapper {
                db: RecordingDB::default(),
                ovm_address: None,
                normalize_state_key: normalize,
                zksync: false,
            };
            let address = Address::repeat_byte(0x11);
            let index = U256::from(0x8000_0001u64) << 248usize;

            let scalar = wrapper.get_storage(&address, &index).unwrap();
            let batched = wrapper.get_storages(&[(address, index)]).unwrap();
            assert_eq!(batched, vec![scalar]);
            let keys = wrapper.db.storage_keys.borrow();
            assert_eq!(keys[0], keys[1], "normalize={normalize}");

            let scalar = wrapper.get_account(&address).unwrap();
            let batched = wrapper.get_accounts(&[address]).unwrap();
            assert_eq!(batched, vec![scalar]);
            let keys = wrapper.db.basic_keys.borrow();
            assert_eq!(keys[0], keys[1]);
        }
    }

    /// The evm2 batch keeps the OVM balance override like the revm one.
    #[test]
    fn evm2_batched_basic_keeps_ovm_balance_override() {
        let ovm_address = H256::repeat_byte(0x42);
        let wrapper = EvmStorageWrapper {
            db: RecordingDB::default(),
            ovm_address: Some(ovm_address),
            normalize_state_key: true,
            zksync: false,
        };
        let address = Address::repeat_byte(0x11);

        let batched = wrapper.get_accounts(&[address]).unwrap();
        let account = batched[0].as_ref().unwrap();
        // Balance overridden from the OVM storage slot, nonce untouched.
        assert_eq!(account.balance, U256::from(42u64));
        assert_eq!(account.nonce, 7);
        // The balance slot is keyed by the raw (non-normalized) OVM key.
        let keys = wrapper.db.storage_keys.borrow();
        assert_eq!(
            keys[0],
            (ovm_address, keccak256(get_ovm_balance_key(address)).into())
        );
    }

    #[test]
    fn test_zksync_era_basic_ref() {
        let wrapper = EvmStorageWrapper {
            db: RecordingDB::default(),
            ovm_address: None,
            normalize_state_key: false,
            zksync: true,
        };
        let address = Address::repeat_byte(0x22);

        let account = wrapper.basic_ref(address).unwrap().unwrap();
        assert_eq!(account.balance, U256::from(42u64));
        // In RecordingDB, storage returns 42, so nonce is 42 & u128::MAX = 42
        assert_eq!(account.nonce, 42);

        let keys = wrapper.db.storage_keys.borrow();
        assert_eq!(keys.len(), 3);
        // Balance checked at ERA_BASE_TOKEN_ADDRESS (0x800a)
        assert_eq!(keys[0].0, keccak256(ERA_BASE_TOKEN_ADDRESS.as_slice()));
        assert_eq!(
            keys[0].1,
            keccak256(get_era_balance_key(address).as_slice())
        );
        // Nonce checked at ERA_NONCE_HOLDER_ADDRESS (0x8003)
        assert_eq!(keys[1].0, keccak256(ERA_NONCE_HOLDER_ADDRESS.as_slice()));
        assert_eq!(keys[1].1, keccak256(get_era_nonce_key(address).as_slice()));
        // Code hash checked at ERA_ACCOUNT_CODE_ADDRESS (0x8002)
        assert_eq!(keys[2].0, keccak256(ERA_ACCOUNT_CODE_ADDRESS.as_slice()));
        assert_eq!(keys[2].1, keccak256(get_era_code_key(address).as_slice()));
    }

    #[test]
    fn test_get_ovm_balance_key() {
        let address = Address::from_str("0x455875815af7E846317D9E73e9Ea65d19EC58A82").unwrap();
        let expected_key =
            H256::from_str("0x0f3a88bb217e688cf0fede2f015e98298b832dcc3e2e4aa014ec244f1c785da6")
                .unwrap();
        assert_eq!(get_ovm_balance_key(address), expected_key);
    }

    #[test]
    fn test_normalize_state_key() {
        let key =
            H256::from_str("0xb53127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103")
                .unwrap();

        let key2 =
            H256::from_str("0xb43127684a568b3173ae13b9f8a6016e243e63b6e8ee1178d6a717850b5d6103")
                .unwrap();
        assert_eq!(to_normalize_state_key(key.into()), key2);
    }

    #[test]
    fn batched_storage_ring_cache_matches_scalar_on_interleaved_addresses() {
        for normalize in [false, true] {
            let wrapper = EvmStorageWrapper {
                db: RecordingDB::default(),
                ovm_address: None,
                normalize_state_key: normalize,
                zksync: false,
            };
            // Interleave 7 distinct contracts (> 4-entry ring capacity) plus
            // consecutive runs and exact duplicates.
            let mut pairs = Vec::new();
            for round in 0..3u64 {
                for addr_id in [0u8, 1, 2, 0, 1, 3, 4, 5, 6, 2, 6] {
                    let addr = Address::repeat_byte(0x20 + addr_id);
                    let slot = (U256::from(0x80u64 | round) << 248usize) | U256::from(addr_id);
                    pairs.push((addr, slot));
                }
            }
            for &(addr, slot) in &pairs {
                let _ = wrapper.storage_ref(addr, slot).unwrap();
            }
            let scalar_keys = wrapper.db.storage_keys.borrow().clone();
            wrapper.db.storage_keys.borrow_mut().clear();

            let _ = wrapper.storage_many_ref(&pairs).unwrap();
            let batched_keys = wrapper.db.storage_keys.borrow().clone();
            assert_eq!(batched_keys, scalar_keys, "normalize={normalize}");
        }
    }
}
