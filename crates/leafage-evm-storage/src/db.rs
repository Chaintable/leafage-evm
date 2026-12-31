use crate::db_impl::StorageError;
use crate::interface::{BlockContext, Evm2State, EvmStorageWrite, RevmState, StateDB, StateTypes};
use crate::metrics::STORAGE_METRICS;
use auto_impl::auto_impl;
use leafage_evm_types::{
    AccountInfo, BlockId, BlockInfo, BlockStorageDiff, Bytecode, Bytes, NewAccount, H256, U256,
};
use quick_cache::sync::{Cache as QuickCache, DefaultLifecycle};
use quick_cache::{DefaultHashBuilder, OptionsBuilder, Weighter};
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use tracing::{debug, info, trace};

/// The smallest share of a byte-weighted cache one shard holds. A shard
/// admits no entry larger than about 97 % of its share, so this bounds the
/// shard count: the largest supported contract (Metis, 2 457 600 bytes) with
/// its jump table weighs about 2.8 MB.
const MIN_SHARD_BYTES: u64 = 4 * 1024 * 1024;

/// A cache of `capacity_bytes` weighed by `weighter`, with no more shards
/// than keep each at [`MIN_SHARD_BYTES`]: large contracts still fit when the
/// budget is small. `typical_entry_bytes` sizes the table.
pub(crate) fn byte_weighted_cache<K, V, W>(
    capacity_bytes: u64,
    typical_entry_bytes: u64,
    weighter: W,
) -> QuickCache<K, V, W>
where
    K: Eq + Hash,
    V: Clone,
    W: Weighter<K, V> + Clone,
{
    let default_shards = std::thread::available_parallelism().map_or(4, |n| n.get() * 4);
    let shards = usize::try_from(capacity_bytes / MIN_SHARD_BYTES)
        .unwrap_or(usize::MAX)
        .clamp(1, default_shards);
    // quick_cache rounds the shard count up to a power of two; round down
    // so no shard falls below its minimum.
    let shards = 1 << shards.ilog2();
    let options = OptionsBuilder::new()
        .estimated_items_capacity(
            (capacity_bytes / typical_entry_bytes.max(1))
                .try_into()
                .unwrap_or(usize::MAX),
        )
        .weight_capacity(capacity_bytes)
        .shards(shards)
        .build()
        .expect("valid cache options");
    QuickCache::with_options(
        options,
        weighter,
        DefaultHashBuilder::default(),
        DefaultLifecycle::default(),
    )
}

/// Default weighted capacity (MB) of the analyzed-bytecode cache.
const DEFAULT_ANALYZED_CODE_CACHE_MB: u64 = 128;

/// Approximate fixed cost of one cache entry (key, `Arc`s, cache metadata).
const ANALYZED_CODE_ENTRY_OVERHEAD: usize = 128;

/// Weighs an analyzed contract: padded code bytes, the one-bit-per-byte jump
/// table, and an allowance for the key and per-entry bookkeeping.
#[derive(Clone, Copy)]
pub(crate) struct AnalyzedCodeWeighter;

impl Weighter<H256, Bytecode> for AnalyzedCodeWeighter {
    fn weight(&self, _: &H256, code: &Bytecode) -> u64 {
        let len = code.bytes_slice().len();
        (len + len.div_ceil(8) + ANALYZED_CODE_ENTRY_OVERHEAD) as u64
    }
}

impl Weighter<H256, evm2::bytecode::Bytecode> for AnalyzedCodeWeighter {
    fn weight(&self, _: &H256, code: &evm2::bytecode::Bytecode) -> u64 {
        // Reserve the eventual jump table without forcing lazy analysis.
        let table = if code.is_legacy() {
            code.len().div_ceil(8)
        } else {
            0
        };
        (code.bytes_slice().len() + table + ANALYZED_CODE_ENTRY_OVERHEAD) as u64
    }
}

/// Typical weight of an analyzed contract, to size the cache's table.
const TYPICAL_ANALYZED_CODE_BYTES: u64 = 8 * 1024;

pub(crate) static ANALYZED_CODE_CACHE_BYTES: LazyLock<u64> = LazyLock::new(|| {
    let mb = std::env::var("ANALYZED_CODE_CACHE_MB")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_ANALYZED_CODE_CACHE_MB);
    if mb == 0 {
        info!(target = "storage", "analyzed bytecode cache disabled");
    } else {
        info!(
            target = "storage",
            "analyzed bytecode cache enabled: {}MB", mb
        );
    }
    mb.saturating_mul(1024 * 1024)
});

/// Process-wide cache of native bytecode by code hash. Clones share the jump
/// table across requests, whether built on decode (revm) or first use (evm2).
/// Repeated analysis took ~4% of node CPU on a revm historical-read workload.
/// Each engine allocates its cache on first use. `ANALYZED_CODE_CACHE_MB=0`
/// disables both.
pub(crate) struct AnalyzedCodeCache<S: StateTypes> {
    entries: Option<QuickCache<H256, S::Code, AnalyzedCodeWeighter>>,
}

static REVM_CACHE_INIT: AtomicBool = AtomicBool::new(false);
static EVM2_CACHE_INIT: AtomicBool = AtomicBool::new(false);

pub(crate) static REVM_CODE_CACHE: LazyLock<AnalyzedCodeCache<RevmState>> = LazyLock::new(|| {
    let cache = AnalyzedCodeCache::new();
    REVM_CACHE_INIT.store(true, Ordering::Release);
    cache
});
pub(crate) static EVM2_CODE_CACHE: LazyLock<AnalyzedCodeCache<Evm2State>> = LazyLock::new(|| {
    let cache = AnalyzedCodeCache::new();
    EVM2_CACHE_INIT.store(true, Ordering::Release);
    cache
});

/// Check whether `hash` is currently resident in any initialized analyzed
/// bytecode cache without perturbing cache eviction metadata or initializing
/// an unused engine's cache.
pub(crate) fn has_analyzed_code(hash: &H256) -> bool {
    if REVM_CACHE_INIT.load(Ordering::Acquire)
        && REVM_CODE_CACHE
            .entries
            .as_ref()
            .is_some_and(|cache| cache.peek(hash).is_some())
    {
        return true;
    }
    if EVM2_CACHE_INIT.load(Ordering::Acquire)
        && EVM2_CODE_CACHE
            .entries
            .as_ref()
            .is_some_and(|cache| cache.peek(hash).is_some())
    {
        return true;
    }
    false
}

/// Look up raw contract bytecode from whichever analyzed-bytecode cache(s)
/// have been initialized, without forcing initialization of an unused
/// engine's cache. Returns zero-copy `Bytes` on hit.
pub(crate) fn get_analyzed_raw_code(hash: &H256) -> Option<Bytes> {
    if REVM_CACHE_INIT.load(Ordering::Acquire) {
        if let Some(code) = REVM_CODE_CACHE
            .entries
            .as_ref()
            .and_then(|cache| cache.get(hash))
        {
            return Some(RevmState::raw_code(&code));
        }
    }
    if EVM2_CACHE_INIT.load(Ordering::Acquire) {
        if let Some(code) = EVM2_CODE_CACHE
            .entries
            .as_ref()
            .and_then(|cache| cache.get(hash))
        {
            return Some(Evm2State::raw_code(&code));
        }
    }
    None
}

impl<S: StateTypes> AnalyzedCodeCache<S>
where
    AnalyzedCodeWeighter: Weighter<H256, S::Code>,
{
    fn new() -> Self {
        let bytes = *ANALYZED_CODE_CACHE_BYTES;
        Self {
            entries: (bytes != 0).then(|| {
                byte_weighted_cache(bytes, TYPICAL_ANALYZED_CODE_BYTES, AnalyzedCodeWeighter)
            }),
        }
    }

    #[inline]
    pub(crate) fn insert(&self, hash: H256, code: S::Code) -> bool {
        let Some(cache) = &self.entries else {
            return false;
        };
        cache.insert(hash, code);
        cache.peek(&hash).is_some()
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.as_ref().map_or(0, |c| c.len())
    }

    fn decode_and_cache(&self, db: &impl StateDBRead, hash: H256, raw: Option<Bytes>) -> S::Code {
        let Some(raw) = raw else {
            return S::Code::default();
        };
        let code = S::code(raw.clone());
        if self.insert(hash, code.clone()) {
            db.mark_code_analyzed(hash);
        } else {
            db.cache_raw_code(hash, raw);
        }
        code
    }

    fn read(&self, db: &impl StateDBRead, hash: H256) -> Result<S::Code, StorageError> {
        let Some(cache) = &self.entries else {
            return Ok(db.read_code(hash)?.map(S::code).unwrap_or_default());
        };
        if let Some(code) = cache.get(&hash) {
            return Ok(code);
        }
        Ok(self.decode_and_cache(db, hash, db.read_code_for_analysis(hash)?))
    }

    fn read_many(
        &self,
        db: &impl StateDBRead,
        hashes: &[H256],
    ) -> Result<Vec<S::Code>, StorageError> {
        let Some(cache) = &self.entries else {
            return Ok(db
                .read_code_many(hashes)?
                .into_iter()
                .map(|raw| raw.map(S::code).unwrap_or_default())
                .collect());
        };
        let mut missing = Vec::new();
        let mut out: Vec<_> = hashes
            .iter()
            .map(|hash| {
                let hit = cache.get(hash);
                if hit.is_none() {
                    missing.push(*hash);
                }
                hit
            })
            .collect();
        if !missing.is_empty() {
            let raw = db.read_code_many_for_analysis(&missing)?;
            let slots = out.iter_mut().filter(|slot| slot.is_none());
            for (slot, (hash, code)) in slots.zip(missing.into_iter().zip(raw)) {
                *slot = Some(self.decode_and_cache(db, hash, code));
            }
        }
        Ok(out.into_iter().map(Option::unwrap_or_default).collect())
    }

    fn read_raw(&self, db: &impl StateDBRead, hash: H256) -> Result<Bytes, StorageError> {
        if let Some(code) = self.entries.as_ref().and_then(|cache| cache.get(&hash)) {
            return Ok(S::raw_code(&code));
        }
        Ok(db.read_code(hash)?.unwrap_or_default())
    }

    fn read_raw_many(
        &self,
        db: &impl StateDBRead,
        hashes: &[H256],
    ) -> Result<Vec<Bytes>, StorageError> {
        let cache = self.entries.as_ref();
        let mut out: Vec<Option<Bytes>> = hashes
            .iter()
            .map(|hash| cache.and_then(|c| c.get(hash)).map(|b| S::raw_code(&b)))
            .collect();
        let missing: Vec<H256> = hashes
            .iter()
            .zip(&out)
            .filter(|(_, hit)| hit.is_none())
            .map(|(hash, _)| *hash)
            .collect();
        if !missing.is_empty() {
            let mut read = db.read_code_many(&missing)?.into_iter();
            for slot in out.iter_mut() {
                if slot.is_none() {
                    *slot = Some(read.next().flatten().unwrap_or_default());
                }
            }
        }
        Ok(out.into_iter().map(Option::unwrap_or_default).collect())
    }
}

#[auto_impl(&, Box, Arc)]
pub trait BlockIterator: Send + Sync + 'static {
    /// block num -> block info
    fn block_info_iter(&self) -> impl Iterator<Item = Result<BlockInfo, StorageError>>;

    /// block num -> block hash
    fn block_hash_iter(&self) -> impl Iterator<Item = Result<(u64, H256), StorageError>>;
}

/// [`StateDBRead`] offers read-only access to the state database.
#[auto_impl(&, Box, Arc)]
pub trait StateDBRead {
    /// latest block hash
    fn read_latest_block_hash(&self) -> Result<H256, StorageError>;

    /// block hash -> block info
    fn read_block_info(&self, block_hash: H256) -> Result<Option<BlockInfo>, StorageError>;

    /// block hash -> shared block info (avoids cloning when cached as `Arc`).
    fn read_block_info_arc(
        &self,
        block_hash: H256,
    ) -> Result<Option<Arc<BlockInfo>>, StorageError> {
        Ok(self.read_block_info(block_hash)?.map(Arc::new))
    }

    /// block num -> block hash
    fn read_block_hash(&self, block_num: u64) -> Result<H256, StorageError>;

    /// account address -> raw account
    fn read_account(&self, address: H256) -> Result<Option<NewAccount>, StorageError>;

    /// code hash -> code
    fn read_code(&self, code_hash: H256) -> Result<Option<Bytes>, StorageError>;

    /// Read contract code for EVM bytecode analysis: reuses any existing raw
    /// cache hit in memory, and on a miss fetches from storage without raw
    /// cache admission (since the caller promotes into `AnalyzedCodeCache`).
    fn read_code_for_analysis(&self, code_hash: H256) -> Result<Option<Bytes>, StorageError> {
        self.read_code(code_hash)
    }

    /// Record that `code_hash` exists in this database and is now admitted to
    /// `AnalyzedCodeCache`, replacing any raw payload copy with a lightweight
    /// database-local membership marker.
    fn mark_code_analyzed(&self, _code_hash: H256) {}

    /// Admit raw `code` into any backend-level raw code cache as a fallback
    /// when `AnalyzedCodeCache` is disabled or rejects an overweight entry.
    fn cache_raw_code(&self, _code_hash: H256, _code: Bytes) {}

    /// account address | storage index -> storage value
    fn read_storage(&self, address: H256, key: H256) -> Result<U256, StorageError>;

    /// Batched [`StateDBRead::read_account`]: one result per input, same
    /// order. Backends with batched reads override the scalar default.
    fn read_account_many(
        &self,
        addresses: &[H256],
    ) -> Result<Vec<Option<NewAccount>>, StorageError> {
        addresses
            .iter()
            .map(|address| self.read_account(*address))
            .collect()
    }

    /// Batched [`StateDBRead::read_code`]: one result per input, same order.
    fn read_code_many(&self, code_hashes: &[H256]) -> Result<Vec<Option<Bytes>>, StorageError> {
        code_hashes
            .iter()
            .map(|code_hash| self.read_code(*code_hash))
            .collect()
    }

    /// Batched [`StateDBRead::read_code_for_analysis`].
    fn read_code_many_for_analysis(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Bytes>>, StorageError> {
        self.read_code_many(code_hashes)
    }

    /// Batched [`StateDBRead::read_storage`] over `(address, key)` pairs:
    /// one result per input, same order.
    fn read_storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, StorageError> {
        keys.iter()
            .map(|(address, key)| self.read_storage(*address, *key))
            .collect()
    }

    /// Whether eager batched prefetch is recommended for this backend.
    /// Explicit `*_many` calls may still batch when this is false (e.g.
    /// archive); correctness never depends on this performance hint.
    fn supports_batched_reads(&self) -> bool {
        false
    }

    /// The slots of `address` holding a non-zero value, with the value, or
    /// `None` if the backend cannot list them (only the RocksDB archive
    /// can). For writing out the storage an account lost when destroyed.
    fn read_storage_slots(
        &self,
        _address: H256,
    ) -> Result<Option<Vec<(H256, U256)>>, StorageError> {
        Ok(None)
    }
}

#[auto_impl(&, Box, Arc)]
pub trait LatestStateDBIterator: Send + Sync + 'static {
    /// account address -> raw account
    fn account_iter(&self) -> impl Iterator<Item = Result<(H256, NewAccount), StorageError>>;

    /// code hash -> code
    fn code_iter(&self) -> impl Iterator<Item = Result<(H256, Bytes), StorageError>>;

    /// account address | storage index -> storage value
    fn storage_iter(&self) -> impl Iterator<Item = Result<(H256, H256, U256), StorageError>>;
}

/// [`StateDBWrite`] offers write-only access to the state database.
#[auto_impl(& , Box, Arc)]
pub trait StateDBWrite: Send + Sync + 'static {
    type DBWriteBatch: Send;

    /// prepare write batch for write
    fn prepare_write_batch(&self) -> Result<Self::DBWriteBatch, StorageError>;

    /// latest block hash
    fn write_latest_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_hash: H256,
    ) -> Result<(), StorageError>;

    /// block hash -> block info
    fn write_block_info(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_info: BlockInfo,
    ) -> Result<(), StorageError>;

    /// block num -> block hash
    fn write_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_num: u64, // only for archive db
        block_hash: H256,
    ) -> Result<(), StorageError>;

    /// account address -> raw account
    fn write_account(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        block_num: u64, // only for archive db
        raw_account: Option<NewAccount>,
    ) -> Result<(), StorageError>;

    /// code hash -> code
    fn write_code(
        &self,
        batch: &mut Self::DBWriteBatch,
        code_hash: H256,
        code: Bytes,
    ) -> Result<(), StorageError>;

    /// account address | storage index -> storage value
    fn write_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        key: H256,
        block_num: u64,
        value: U256,
    ) -> Result<(), StorageError>;

    /// Clear the storage of `address`, deleted at `block_num`, for backends
    /// that keep it otherwise (archive).
    fn clear_storage(
        &self,
        _batch: &mut Self::DBWriteBatch,
        _address: H256,
        _block_num: u64,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// commit write batch
    fn commit(&self, batch: Self::DBWriteBatch) -> Result<(), StorageError>;
}

/// [`StateDBWrapper`] wraps a [`StateDBRead`] to implements [`BlockContext`]、[`StateDB`] and [`EvmStorageWrite`].
#[derive(Debug)]
pub struct StateDBWrapper<T>(pub T);

impl<T> Clone for StateDBWrapper<T>
where
    T: Clone,
{
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> BlockContext for StateDBWrapper<T>
where
    T: StateDBRead,
{
    type Error = StorageError;

    fn block_info(&self) -> Result<BlockInfo, Self::Error> {
        let latest_block_hash = self.0.read_latest_block_hash()?;
        Ok(self.0.read_block_info(latest_block_hash)?.unwrap())
    }

    fn block_info_arc(&self) -> Result<Arc<BlockInfo>, Self::Error> {
        let latest_block_hash = self.0.read_latest_block_hash()?;
        Ok(self.0.read_block_info_arc(latest_block_hash)?.unwrap())
    }
}

impl<T> StateDB for StateDBWrapper<T>
where
    T: StateDBRead,
{
    type Error = StorageError;

    fn basic(&self, address: H256) -> Result<Option<AccountInfo>, Self::Error> {
        let raw_account_info = self.0.read_account(address.into())?;
        if let Some(raw_account_info) = raw_account_info {
            Ok(Some(raw_account_info.into()))
        } else {
            Ok(None)
        }
    }
    /// Get account code by its hash
    fn code_by_hash(&self, code_hash: H256) -> Result<Bytecode, Self::Error> {
        REVM_CODE_CACHE.read(&self.0, code_hash)
    }
    /// Get storage value of address at index.
    fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error> {
        self.0.read_storage(address.into(), index)
    }

    // History related
    fn block_hash(&self, number: u64) -> Result<H256, Self::Error> {
        Ok(self.0.read_block_hash(number)?.into())
    }

    fn basic_many(&self, addresses: &[H256]) -> Result<Vec<Option<AccountInfo>>, Self::Error> {
        Ok(self
            .0
            .read_account_many(addresses)?
            .into_iter()
            .map(|raw| raw.map(Into::into))
            .collect())
    }

    fn code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytecode>, Self::Error> {
        REVM_CODE_CACHE.read_many(&self.0, code_hashes)
    }

    fn raw_code_by_hash(&self, code_hash: H256) -> Result<Bytes, Self::Error> {
        REVM_CODE_CACHE.read_raw(&self.0, code_hash)
    }

    fn raw_code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, Self::Error> {
        REVM_CODE_CACHE.read_raw_many(&self.0, code_hashes)
    }

    fn storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Self::Error> {
        self.0.read_storage_many(keys)
    }

    fn supports_batched_reads(&self) -> bool {
        self.0.supports_batched_reads()
    }

    fn storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, Self::Error> {
        self.0.read_storage_slots(address)
    }
}

impl<T> StateDB<Evm2State> for StateDBWrapper<T>
where
    T: StateDBRead,
{
    type Error = StorageError;

    fn basic(&self, address: H256) -> Result<Option<evm2::AccountInfo>, Self::Error> {
        Ok(self.0.read_account(address)?.map(Evm2State::account))
    }

    fn code_by_hash(&self, code_hash: H256) -> Result<evm2::bytecode::Bytecode, Self::Error> {
        EVM2_CODE_CACHE.read(&self.0, code_hash)
    }

    fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error> {
        self.0.read_storage(address, index)
    }

    fn block_hash(&self, number: u64) -> Result<H256, Self::Error> {
        self.0.read_block_hash(number)
    }

    fn basic_many(
        &self,
        addresses: &[H256],
    ) -> Result<Vec<Option<evm2::AccountInfo>>, Self::Error> {
        Ok(self
            .0
            .read_account_many(addresses)?
            .into_iter()
            .map(|raw| raw.map(Evm2State::account))
            .collect())
    }

    fn code_by_hash_many(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<evm2::bytecode::Bytecode>, Self::Error> {
        EVM2_CODE_CACHE.read_many(&self.0, code_hashes)
    }

    fn raw_code_by_hash(&self, code_hash: H256) -> Result<Bytes, Self::Error> {
        EVM2_CODE_CACHE.read_raw(&self.0, code_hash)
    }

    fn raw_code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, Self::Error> {
        EVM2_CODE_CACHE.read_raw_many(&self.0, code_hashes)
    }

    fn storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Self::Error> {
        self.0.read_storage_many(keys)
    }

    fn supports_batched_reads(&self) -> bool {
        self.0.supports_batched_reads()
    }

    fn storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, Self::Error> {
        self.0.read_storage_slots(address)
    }
}

impl<T> StateDBWrapper<T>
where
    T: StateDBWrite + StateDBRead,
{
    pub(crate) fn update_block_ref(
        &self,
        block_info: BlockInfo,
        block_diff: &BlockStorageDiff,
    ) -> Result<(), StorageError> {
        let start = std::time::Instant::now();
        let mut batch = self.0.prepare_write_batch()?;
        let block_number = block_info.header.number;
        // Correlate with the fetch-side logs in s3_get_block_diff via the
        // state root. Enable with RUST_LOG=state_diff=debug (or =trace for
        // per-account / per-slot detail).
        debug!(target: "state_diff",
            "commit block {} ({}): root {}, new_accounts {}, deleted_accounts {}, storage_accounts {}, storage_slots {}, new_codes {}",
            block_number,
            block_info.header.hash,
            block_info.header.state_root,
            block_diff.new_accounts.len(),
            block_diff.deleted_accounts.len(),
            block_diff.storage_diffs.len(),
            block_diff.storage_diffs.iter().map(|d| d.diffs.len()).sum::<usize>(),
            block_diff.new_codes.len(),
        );
        self.0
            .write_block_hash(&mut batch, block_info.header.number, block_info.header.hash)?;
        let hash = block_info.header.hash;
        self.0.write_block_info(&mut batch, block_info)?;
        for &account in &block_diff.deleted_accounts {
            trace!(target: "state_diff",
                "commit delete account: block {}, address {}", block_number, account);
            self.0
                .write_account(&mut batch, account, block_number, None)?;
            // The diff lists no storage for a deleted account; clear what it
            // held, before this block's own writes so that those win.
            self.0.clear_storage(&mut batch, account, block_number)?;
        }
        for account in &block_diff.new_accounts {
            trace!(target: "state_diff",
                "commit account: block {}, address {}, balance {}, nonce {}, code_hash {}",
                block_number, account.address, account.balance, account.nonce, account.code_hash);
            self.0.write_account(
                &mut batch,
                account.address,
                block_number,
                Some(account.clone()),
            )?;
        }
        for account_diff in &block_diff.storage_diffs {
            for index_value_pair in &account_diff.diffs {
                trace!(target: "state_diff",
                    "commit storage: block {}, address {}, index {}, value {}",
                    block_number, account_diff.address, index_value_pair.index, index_value_pair.value);
                self.0.write_storage(
                    &mut batch,
                    account_diff.address,
                    index_value_pair.index,
                    block_number,
                    index_value_pair.value,
                )?;
            }
        }
        for new_code in &block_diff.new_codes {
            trace!(target: "state_diff",
                "commit code: block {}, code_hash {}, len {}",
                block_number, new_code.code_hash, new_code.code.len());
            self.0
                .write_code(&mut batch, new_code.code_hash, new_code.code.clone())?;
        }
        self.0.write_latest_block_hash(&mut batch, hash)?;
        self.0.commit(batch)?;
        STORAGE_METRICS
            .commit_block_latency
            .record(start.elapsed().as_secs_f64());
        STORAGE_METRICS.latest_commit_block.set(block_number as f64);
        Ok(())
    }
}

impl<T> EvmStorageWrite for StateDBWrapper<T>
where
    T: StateDBWrite + StateDBRead,
{
    type Error = StorageError;

    fn update_block(
        &self,
        block_info: BlockInfo,
        block_diff: BlockStorageDiff,
    ) -> Result<(), Self::Error> {
        self.update_block_ref(block_info, &block_diff)
    }

    fn update_block_arc(
        &self,
        block_info: BlockInfo,
        block_diff: Arc<BlockStorageDiff>,
    ) -> Result<(), Self::Error> {
        self.update_block_ref(block_info, &block_diff)
    }

    fn last_committed_block(&self) -> Result<Option<BlockInfo>, Self::Error> {
        let latest_block_hash = self.0.read_latest_block_hash()?;
        Ok(self.0.read_block_info(latest_block_hash)?)
    }

    fn mark_code_analyzed(&self, code_hash: H256) {
        self.0.mark_code_analyzed(code_hash);
    }
}

/// [`StateDBProvider`] offers read-only access to the archive database.
#[auto_impl(&, Box, Arc)]
pub trait StateDBProvider: Send + Sync + 'static {
    type StateDBReadWrite: StateDBRead + StateDBWrite + Send + Sync + Clone + Debug + 'static;
    fn db_at(&self, block_arg: BlockId) -> Result<Option<Self::StateDBReadWrite>, StorageError>;

    fn state_at(
        &self,
        block_arg: BlockId,
    ) -> Result<Option<StateDBWrapper<Self::StateDBReadWrite>>, StorageError> {
        let db = self.db_at(block_arg)?;
        Ok(db.map(|db| StateDBWrapper(db)))
    }

    /// Persist advisory runtime caches before graceful shutdown.
    fn on_shutdown(&self) {}
}

#[cfg(test)]
mod analyzed_code_cache_tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A code-only reader that counts how often the backend is consulted.
    #[derive(Default)]
    struct CodeOnly {
        codes: HashMap<H256, Bytes>,
        reads: AtomicUsize,
    }

    impl StateDBRead for CodeOnly {
        fn read_latest_block_hash(&self) -> Result<H256, StorageError> {
            unimplemented!()
        }
        fn read_block_info(&self, _: H256) -> Result<Option<BlockInfo>, StorageError> {
            unimplemented!()
        }
        fn read_block_hash(&self, _: u64) -> Result<H256, StorageError> {
            unimplemented!()
        }
        fn read_account(&self, _: H256) -> Result<Option<NewAccount>, StorageError> {
            unimplemented!()
        }
        fn read_code(&self, code_hash: H256) -> Result<Option<Bytes>, StorageError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            Ok(self.codes.get(&code_hash).cloned())
        }
        fn read_storage(&self, _: H256, _: H256) -> Result<U256, StorageError> {
            unimplemented!()
        }
    }

    fn hash(tag: u8) -> H256 {
        // Distinct from every other test's keys: the cache is process-wide.
        H256::from_slice(&[0xA7, 0xC0, 0xDE, tag].repeat(8))
    }

    /// The cache is configured once per process from the environment.
    fn cache_enabled() -> bool {
        *ANALYZED_CODE_CACHE_BYTES != 0
    }

    #[test]
    fn repeat_code_reads_reuse_the_analyzed_bytecode() {
        // PUSH1 4, JUMP, INVALID, JUMPDEST, STOP
        let code = Bytes::from(vec![0x60, 0x04, 0x56, 0xfe, 0x5b, 0x00]);
        let h = hash(1);
        let reader = CodeOnly {
            codes: HashMap::from([(h, code.clone())]),
            ..Default::default()
        };
        let db = StateDBWrapper(reader);
        let first = StateDB::<RevmState>::code_by_hash(&db, h).unwrap();
        let second = StateDB::<RevmState>::code_by_hash(&db, h).unwrap();
        assert_eq!(first, Bytecode::new_raw(code.0.clone().into()));
        assert_eq!(first, second);
        assert!(first.legacy_jump_table().unwrap().is_valid(4));
        let expected_reads = if cache_enabled() { 1 } else { 2 };
        assert_eq!(db.0.reads.load(Ordering::Relaxed), expected_reads);
    }

    #[test]
    fn missing_code_is_empty_and_not_remembered() {
        let h = hash(2);
        let db = StateDBWrapper(CodeOnly::default());
        assert_eq!(
            StateDB::<RevmState>::code_by_hash(&db, h).unwrap(),
            Bytecode::default()
        );
        assert_eq!(
            StateDB::<RevmState>::code_by_hash(&db, h).unwrap(),
            Bytecode::default()
        );
        assert_eq!(db.0.reads.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn batched_reads_match_scalar_reads_and_fill_the_cache() {
        let (a, b, missing) = (hash(3), hash(4), hash(5));
        let code_a = Bytes::from(vec![0x60, 0x01, 0x00]);
        let code_b = Bytes::from(vec![0x5b, 0x60, 0x00, 0x56]);
        let reader = CodeOnly {
            codes: HashMap::from([(a, code_a.clone()), (b, code_b.clone())]),
            ..Default::default()
        };
        let db = StateDBWrapper(reader);
        // Warm only `a`, then ask for a mixed batch with a duplicate.
        StateDB::<RevmState>::code_by_hash(&db, a).unwrap();
        let batch = StateDB::<RevmState>::code_by_hash_many(&db, &[b, a, missing, b]).unwrap();
        assert_eq!(
            batch,
            vec![
                Bytecode::new_raw(code_b.0.clone().into()),
                Bytecode::new_raw(code_a.0.clone().into()),
                Bytecode::default(),
                Bytecode::new_raw(code_b.0.clone().into()),
            ]
        );
        let reads = db.0.reads.load(Ordering::Relaxed);
        StateDB::<RevmState>::code_by_hash(&db, b).unwrap();
        let expected_reads = if cache_enabled() { reads } else { reads + 1 };
        assert_eq!(db.0.reads.load(Ordering::Relaxed), expected_reads);
    }

    #[test]
    fn evm2_reuses_the_lazy_jump_table_across_readers_and_batches() {
        use alloy::primitives::keccak256;

        // PUSH1 4, JUMP, INVALID, JUMPDEST, STOP, then a distinct test suffix.
        let a = Bytes::from(vec![0x60, 4, 0x56, 0xfe, 0x5b, 0x00, 0xa7, 0xc0, 0xde]);
        let b = Bytes::from(vec![0xef, 0x01, 0x00]); // Short designator stays legacy.
        let (ha, hb) = (keccak256(&a), keccak256(&b));
        let missing = hash(6);
        let reader = || {
            StateDBWrapper(CodeOnly {
                codes: HashMap::from([(ha, a.clone()), (hb, b.clone())]),
                ..Default::default()
            })
        };
        let first = StateDB::<Evm2State>::code_by_hash(&reader(), ha).unwrap();
        let table = first.legacy_jump_table().unwrap();
        assert!(table.is_valid(4));

        let db = reader();
        let batch = StateDB::<Evm2State>::code_by_hash_many(&db, &[hb, ha, missing, hb]).unwrap();
        assert_eq!(batch[0].original_byte_slice(), b.as_ref());
        assert!(batch[0].is_legacy());
        assert_eq!(batch[1], first);
        assert_eq!(
            std::ptr::eq(batch[1].legacy_jump_table().unwrap(), table),
            cache_enabled()
        );
        assert!(batch[2].is_empty());
        assert_eq!(batch[3], batch[0]);

        let reads = db.0.reads.load(Ordering::Relaxed);
        assert_eq!(reads, if cache_enabled() { 3 } else { 4 });
        let again = StateDB::<Evm2State>::code_by_hash(&db, hb).unwrap();
        assert_eq!(again, batch[0]);
        let warm = StateDB::<Evm2State>::code_by_hash_many(&db, &[ha, hb]).unwrap();
        assert_eq!(warm, [first, again]);
        assert_eq!(
            db.0.reads.load(Ordering::Relaxed),
            reads + if cache_enabled() { 0 } else { 3 }
        );
    }

    #[test]
    fn evm2_missing_code_is_not_cached() {
        let key = hash(7);
        let mut db = StateDBWrapper(CodeOnly::default());
        assert!(StateDB::<Evm2State>::code_by_hash(&db, key)
            .unwrap()
            .is_empty());
        assert!(StateDB::<Evm2State>::code_by_hash_many(&db, &[key]).unwrap()[0].is_empty());
        let mut delegation = vec![0xef, 0x01, 0x00];
        delegation.extend_from_slice(&[0x42; 20]);
        db.0.codes.insert(key, Bytes::from(delegation));
        let code = StateDB::<Evm2State>::code_by_hash(&db, key).unwrap();
        assert!(code.is_eip7702());
        assert_eq!(
            code.hash_slow(),
            alloy::primitives::keccak256(code.original_byte_slice())
        );
        assert_eq!(db.0.reads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn byte_caches_admit_the_largest_contracts() {
        // The largest supported contract, analyzed, in the default budget.
        let metis = vec![0u8; 2_457_600];
        let cache = byte_weighted_cache(
            DEFAULT_ANALYZED_CODE_CACHE_MB << 20,
            TYPICAL_ANALYZED_CODE_BYTES,
            AnalyzedCodeWeighter,
        );
        let metis = Bytes::from(metis);
        cache.insert(H256::ZERO, RevmState::code(metis.clone()));
        assert!(cache.get(&H256::ZERO).is_some());

        let cache = byte_weighted_cache(
            DEFAULT_ANALYZED_CODE_CACHE_MB << 20,
            TYPICAL_ANALYZED_CODE_BYTES,
            AnalyzedCodeWeighter,
        );
        cache.insert(H256::ZERO, Evm2State::code(metis));
        assert!(cache.get(&H256::ZERO).is_some());

        // A budget of three minimum shards gets two, not four.
        #[derive(Clone, Copy)]
        struct Len;
        impl Weighter<u64, Bytes> for Len {
            fn weight(&self, _: &u64, v: &Bytes) -> u64 {
                v.len() as u64
            }
        }
        let cache = byte_weighted_cache(3 * MIN_SHARD_BYTES, 8 << 10, Len);
        cache.insert(1, Bytes::from(vec![0u8; 5 << 20]));
        assert!(cache.get(&1).is_some());
    }

    #[test]
    fn raw_code_reads_skip_analysis_cache_pollution_and_reuse_analyzed_hits() {
        let (cold, warm, missing) = (hash(20), hash(21), hash(22));
        let cold_code = Bytes::from(vec![0x60, 0x02, 0x56, 0x5b, 0x00]);
        let warm_code = Bytes::from(vec![0x60, 0x42, 0x60, 0x00, 0x52, 0x00]);
        let reader = CodeOnly {
            codes: HashMap::from([(cold, cold_code.clone()), (warm, warm_code.clone())]),
            ..Default::default()
        };
        let db = StateDBWrapper(reader);

        // Cold raw reads do not insert into REVM_CODE_CACHE: a repeat raw
        // read hits the backend again rather than paying for jumpdest analysis.
        assert_eq!(
            StateDB::<RevmState>::raw_code_by_hash(&db, cold).unwrap(),
            cold_code
        );
        assert_eq!(
            StateDB::<RevmState>::raw_code_by_hash(&db, cold).unwrap(),
            cold_code
        );
        assert_eq!(db.0.reads.load(Ordering::Relaxed), 2);
        if let Some(cache) = REVM_CODE_CACHE.entries.as_ref() {
            assert!(cache.get(&cold).is_none());
        }

        // Once EVM execution analyzes `warm`, raw reads serve original_bytes()
        // straight from REVM_CODE_CACHE with zero extra backend reads.
        let analyzed = StateDB::<RevmState>::code_by_hash(&db, warm).unwrap();
        assert_eq!(analyzed.original_bytes(), warm_code);
        let before = db.0.reads.load(Ordering::Relaxed);
        assert_eq!(
            StateDB::<RevmState>::raw_code_by_hash(&db, warm).unwrap(),
            warm_code
        );
        let batch = StateDB::<RevmState>::raw_code_by_hash_many(
            &db,
            &[warm, cold, missing, warm],
        )
        .unwrap();
        assert_eq!(
            batch,
            vec![warm_code.clone(), cold_code, Bytes::new(), warm_code]
        );
        // Only `cold` and `missing` hit the backend when the cache is enabled.
        let expected_extra = if cache_enabled() { 2 } else { 5 };
        assert_eq!(db.0.reads.load(Ordering::Relaxed), before + expected_extra);
    }
}
