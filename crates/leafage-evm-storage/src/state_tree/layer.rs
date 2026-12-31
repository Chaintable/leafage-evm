use crate::interface::{BlockContext, Evm2State, EvmStorageWrite, RevmState, StateDB, StateTypes};
use crate::state_tree::error::Error;
use leafage_evm_types::{BlockInfo, BlockStorageDiff, Bytes, H256, U256};
use quick_cache::sync::{Cache, DefaultLifecycle, EntryAction, EntryResult};
use quick_cache::UnitWeighter;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::Duration;
use tracing::info;

/// Keys are already uniformly distributed (keccak-derived), and these
/// maps sit on the per-read hot path — use ahash instead of SipHash.
type FastMap<K, V> = HashMap<K, V, ahash::RandomState>;
type FastSet<K> = HashSet<K, ahash::RandomState>;
type FastCache<K, V> = Cache<K, V, UnitWeighter, ahash::RandomState, DefaultLifecycle<K, V>>;

fn new_fast_cache<K: Eq + Hash, V: Clone>(capacity: u64) -> FastCache<K, V> {
    FastCache::with(
        capacity.try_into().unwrap_or(usize::MAX),
        capacity,
        UnitWeighter,
        ahash::RandomState::default(),
        DefaultLifecycle::default(),
    )
}

/// Cache `value` read at height `tag` under `key`, unless the key already
/// holds a value tagged `tag` or higher, or a newer commit has raised
/// `min_tag` above `tag` (preventing an older state handle from repopulating
/// an entry that a newer commit already wrote and subsequently evicted).
/// Atomic per key: an occupied entry is compared and replaced under the shard
/// lock, and a plain `insert` (the commit write-through) that lands while this
/// refill holds the key's placeholder wins, the refill being dropped. Skipped
/// if another refill of the key is in flight.
fn refill<K: Eq + Hash + Clone, V: Clone>(
    cache: &FastCache<K, (u64, V)>,
    min_tag: &AtomicU64,
    key: K,
    tag: u64,
    value: V,
) {
    if tag < min_tag.load(Ordering::Acquire) {
        return;
    }
    let mut value = Some(value);
    let result = cache.entry(&key, Some(Duration::ZERO), |_, current| {
        if current.0 < tag && tag >= min_tag.load(Ordering::Acquire) {
            *current = (tag, value.take().expect("the callback runs once"));
        }
        EntryAction::Retain(())
    });
    if let EntryResult::Vacant(guard) = result {
        if tag >= min_tag.load(Ordering::Acquire) {
            let _ = guard.insert((tag, value.take().expect("the callback did not run")));
        }
    }
}

/// [`LinkedDiffLayer`] is a single linked list that stores the state of the EVM.
///
/// two cases:
/// 1. bottom [`CacheDiskLayer`] (when init).
/// 2. top [`DiffLayer`] -> (top-1) [`DiffLayer`] -> ... -> bottom [`CacheDiskLayer`].
#[derive(Debug)]
pub enum LinkedDiffLayer<T: StateTypes = RevmState> {
    CacheDiskLayer(CacheDiskLayer<T>),
    DiffLayer(DiffLayer<T>),
    Empty,
}

impl<T: StateTypes> LinkedDiffLayer<T> {
    /// commit the diff layer to the db and return the bottom block number.
    pub fn cap_diff_to_db<DB, E>(
        self: Arc<Self>,
        depth_limit: usize,
        statedb: DB,
    ) -> Result<u64, Error<E>>
    where
        DB: EvmStorageWrite<Error = E> + BlockContext<Error = E>,
    {
        let cur = self;
        let mut diff_layers = VecDeque::new();
        diff_layers.push_back(cur);
        loop {
            let cur = diff_layers.back().unwrap();
            if cur.is_cache_layer() {
                break;
            }
            let next = cur.unwrap_diff_layer().next.read().unwrap().clone();
            diff_layers.push_back(next);
        }
        let cache_layer = diff_layers.pop_back().unwrap();
        let mut bottom_num: u64 = 0;
        while diff_layers.len() > depth_limit {
            let diff_layer = diff_layers.pop_back().unwrap();
            // commit the diff layer to the db
            bottom_num = diff_layer.unwrap_diff_layer().block_info.header.number;
            cache_layer
                .unwrap_cache_layer()
                .commit(diff_layer.clone(), &statedb)?;
            *diff_layer.unwrap_diff_layer().next.write().unwrap() = cache_layer.clone();
            if let Some(next_diff_layer) = diff_layers.back() {
                *next_diff_layer.unwrap_diff_layer().next.write().unwrap() = cache_layer.clone();
            }
        }
        if bottom_num == 0 {
            // Metadata-only handle (block_info_arc). `None` disables cache
            // refills; block_info_arc itself reads old_diff_layer / statedb.
            bottom_num = HybridStateDB::new(cache_layer.clone(), statedb, None)
                .block_info_arc()?
                .header
                .number;
        }
        Ok(bottom_num)
    }
}

impl<T: StateTypes> LinkedDiffLayer<T> {
    #[inline]
    pub fn is_diff_layer(&self) -> bool {
        match self {
            LinkedDiffLayer::DiffLayer(_) => true,
            _ => false,
        }
    }

    #[inline]
    pub fn is_cache_layer(&self) -> bool {
        match self {
            LinkedDiffLayer::CacheDiskLayer(_) => true,
            _ => false,
        }
    }

    #[inline]
    pub fn diff_layer(&self) -> Option<&DiffLayer<T>> {
        match self {
            LinkedDiffLayer::DiffLayer(diff) => Some(diff),
            _ => None,
        }
    }

    #[inline]
    pub fn unwrap_diff_layer(&self) -> &DiffLayer<T> {
        match self {
            LinkedDiffLayer::DiffLayer(diff) => diff,
            _ => panic!("unwrap_diff_layer"),
        }
    }

    #[inline]
    pub fn cache_layer(&self) -> Option<&CacheDiskLayer<T>> {
        match self {
            LinkedDiffLayer::CacheDiskLayer(cache) => Some(cache),
            _ => None,
        }
    }

    #[inline]
    pub fn unwrap_cache_layer(&self) -> &CacheDiskLayer<T> {
        match self {
            LinkedDiffLayer::CacheDiskLayer(cache) => cache,
            _ => panic!("unwrap_cache_layer"),
        }
    }
}

/// [`CacheDiskLayer`] is the bottom layer of the linked list. It backs the
/// on-disk DB and caches recently committed state.
///
/// Each entry is tagged with a block height (commit block_num for
/// write-through, handle snapshot for refill). Refills go through
/// [`refill`], so the "only overwrite if new tag is strictly higher" rule
/// holds atomically — no TOCTOU window between the tag check and the write.
pub type CommitDiffObserver = Arc<dyn Fn(u64, Arc<BlockStorageDiff>) + Send + Sync>;

pub struct CacheDiskLayer<T: StateTypes = RevmState> {
    accounts: FastCache<H256, (u64, Option<T::Account>)>,
    storages: FastCache<(H256, H256), (u64, U256)>,
    block_hashes: FastCache<u64, (u64, H256)>,
    /// Highest committed block at which an account was deleted. Guarded by
    /// `has_deleted_accounts` so the common path (no deletions since startup)
    /// takes no lock on storage cache hits.
    deleted_accounts: RwLock<FastMap<H256, u64>>,
    has_deleted_accounts: AtomicBool,
    old_diff_layer: Mutex<Option<Arc<LinkedDiffLayer<T>>>>,
    /// Latest committed block height. Published after write-through so
    /// handles snapshotting it find the diff's keys already tagged.
    committed_height: AtomicU64,
    /// Minimum refill tag accepted by [`refill`]. Raised *before* each commit's
    /// disk and cache write-through so older pinned handles can never re-insert
    /// stale values into entries evicted after a newer commit.
    min_refill_height: AtomicU64,
    /// Optional non-blocking observer notified after each canonical block diff
    /// is durably committed to disk.
    commit_observer: RwLock<Option<CommitDiffObserver>>,
    /// When false the caches are never read or written and every read
    /// goes to the disk DB.
    enabled: bool,
}

impl<T: StateTypes> std::fmt::Debug for CacheDiskLayer<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheDiskLayer")
            .field(
                "committed_height",
                &self.committed_height.load(Ordering::Relaxed),
            )
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

impl<T: StateTypes> CacheDiskLayer<T> {
    pub fn new(
        accounts_cache_size: usize,
        storage_cache_size: usize,
        _contract_cache_size: usize,
        initial_committed_height: u64,
        enabled: bool,
    ) -> Self {
        // Analyzed contract bytecode is content-addressed by keccak256 and
        // immutable across blocks, so it is cached once in the process-wide
        // byte-weighted `ANALYZED_CODE_CACHE` rather than duplicated here.
        // When disabled, build with capacity 0; the caches are never
        // consulted but the fields still need valid values.
        let (a, s, b) = if enabled {
            (accounts_cache_size as u64, storage_cache_size as u64, 1_000)
        } else {
            (0, 0, 0)
        };
        Self {
            accounts: new_fast_cache(a),
            storages: new_fast_cache(s),
            block_hashes: new_fast_cache(b),
            deleted_accounts: RwLock::new(FastMap::default()),
            has_deleted_accounts: AtomicBool::new(false),
            old_diff_layer: Mutex::new(None),
            committed_height: AtomicU64::new(initial_committed_height),
            min_refill_height: AtomicU64::new(initial_committed_height),
            commit_observer: RwLock::new(None),
            enabled,
        }
    }

    pub fn set_commit_observer(&self, observer: CommitDiffObserver) {
        *self
            .commit_observer
            .write()
            .unwrap_or_else(|err| err.into_inner()) = Some(observer);
    }

    pub fn clear_commit_observer(&self) {
        *self
            .commit_observer
            .write()
            .unwrap_or_else(|err| err.into_inner()) = None;
    }

    #[inline]
    fn get_storage(&self, key: &(H256, H256)) -> Option<U256> {
        let (tag, value) = self.storages.get(key)?;
        if self.has_deleted_accounts.load(Ordering::Acquire)
            && self
                .deleted_accounts
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .get(&key.0)
                .is_some_and(|&del_block| tag < del_block)
        {
            return None;
        }
        Some(value)
    }

    /// Refill tag for handles built on top of this layer. `None` when
    /// the cache is disabled so callers skip refill entirely.
    #[inline]
    pub fn cache_view_height(&self) -> Option<u64> {
        if self.enabled {
            Some(self.committed_height.load(Ordering::Acquire))
        } else {
            None
        }
    }

    #[inline]
    fn old_diff_layer_lock(&self) -> MutexGuard<'_, Option<Arc<LinkedDiffLayer<T>>>> {
        self.old_diff_layer
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    #[inline]
    pub(crate) fn last_committed_diff_layer(&self) -> Option<Arc<LinkedDiffLayer<T>>> {
        self.old_diff_layer_lock().clone()
    }

    pub fn commit<DB, E>(&self, diff_layer: Arc<LinkedDiffLayer<T>>, db: &DB) -> Result<(), E>
    where
        DB: EvmStorageWrite<Error = E> + BlockContext<Error = E>,
    {
        let diff = diff_layer.unwrap_diff_layer();
        let block_num = diff.block_info.header.number;
        info!(target: "storage",
            "commit diff layer to db, block number: {}, block hash: {}, account cache size: {}, storage cache size: {}, contract cache size: {}",
            diff.block_info.header.number, diff.block_info.header.hash,
            self.accounts.len(), self.storages.len(), T::code_cache_len()
        );

        let old_head = self.old_diff_layer_lock().clone();
        if let Some(old_head) = old_head {
            // A sibling branch forked directly off `old_head` still links to it
            // until that branch itself reaches `depth_limit`; skip re-committing
            // the anchor that is already on disk.
            if old_head.unwrap_diff_layer().block_info.header.hash == diff.block_info.header.hash {
                return Ok(());
            }
            assert_eq!(
                old_head.unwrap_diff_layer().block_info.header.hash,
                diff.block_info.header.parent_hash
            );
        }

        // Raise `min_refill_height` before disk/cache mutation so any older
        // handle (`tag < block_num`) cannot repopulate an evicted entry with
        // pre-`block_num` state. Deliberately not rolled back on error: if a
        // multi-step backend (e.g. Archive v4 `commit` + `flush_if_due`)
        // partially published `block_num` before returning `Err`, keeping
        // `min_refill_height == block_num` suppresses cache refills until a
        // retry reconciles `committed_height` to `block_num`.
        self.min_refill_height.store(block_num, Ordering::Release);
        db.update_block_arc(diff.block_info.as_ref().clone(), diff.block_diff.clone())?;
        *self.old_diff_layer_lock() = Some(diff_layer.clone());

        for (key, value) in diff.contracts.iter() {
            if T::cache_code(*key, value.clone()) {
                db.mark_code_analyzed(*key);
            }
        }

        if self.enabled {
            // Unconditional write-through. Safe because (a) commits are
            // serialized so block_num is monotonically increasing, and
            // (b) any existing tag at this point is < block_num (refills
            // tag with committed_height which has not yet advanced to
            // block_num) — so a CAS would always pass.
            if !diff.deleted_accounts.is_empty() {
                let mut deleted = self
                    .deleted_accounts
                    .write()
                    .unwrap_or_else(|err| err.into_inner());
                for &addr in diff.deleted_accounts.iter() {
                    deleted.insert(addr, block_num);
                }
                self.has_deleted_accounts.store(true, Ordering::Release);
            }
            for (key, value) in diff.accounts.iter() {
                self.accounts.insert(*key, (block_num, value.clone()));
            }
            for (key, value) in diff.storage.iter() {
                self.storages.insert(*key, (block_num, *value));
            }
            self.block_hashes
                .insert(block_num, (block_num, diff.block_info.header.hash));
        }

        // Publish AFTER write-through: later handles snapshot block_num
        // and find diff keys already tagged, so their refills skip.
        self.committed_height.store(block_num, Ordering::Release);

        if !diff.block_diff.new_accounts.is_empty() || !diff.block_diff.storage_diffs.is_empty() {
            let observer = self
                .commit_observer
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            if let Some(observer) = observer {
                observer(block_num, diff.block_diff.clone());
            }
        }

        Ok(())
    }
}

/// Immutable merged overlay over a contiguous run of 4, 16, or 64 [`DiffLayer`]s.
///
/// Merging preserves exact block ordering and account-deletion storage barriers:
/// for two consecutive segments `newer` over `older`,
/// - `accounts` / `contracts` take `newer` over `older`,
/// - `deleted_accounts = older.deleted_accounts ∪ newer.deleted_accounts`,
/// - `storage` retains `older.storage` entries whose address is NOT in
///   `newer.deleted_accounts`, overridden by `newer.storage`.
#[derive(Debug)]
pub(crate) struct MergedDiffSegment<T: StateTypes = RevmState> {
    accounts: FastMap<H256, Option<T::Account>>,
    storage: FastMap<(H256, H256), U256>,
    contracts: FastMap<H256, T::Code>,
    deleted_accounts: FastSet<H256>,
}

impl<T: StateTypes> MergedDiffSegment<T> {
    fn empty() -> Arc<Self> {
        Arc::new(Self {
            accounts: FastMap::default(),
            storage: FastMap::default(),
            contracts: FastMap::default(),
            deleted_accounts: FastSet::default(),
        })
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.storage.is_empty()
            && self.contracts.is_empty()
            && self.deleted_accounts.is_empty()
    }

    /// Merge `layers` ordered newest (`0`) to oldest (`len - 1`).
    fn from_layers(layers: &[Arc<LinkedDiffLayer<T>>]) -> Arc<Self> {
        if layers.iter().all(|l| l.unwrap_diff_layer().is_empty()) {
            return Self::empty();
        }
        let mut acct_cap = 0usize;
        let mut stor_cap = 0usize;
        let mut code_cap = 0usize;
        let mut del_cap = 0usize;
        for layer in layers {
            let d = layer.unwrap_diff_layer();
            acct_cap += d.accounts.len();
            stor_cap += d.storage.len();
            code_cap += d.contracts.len();
            del_cap += d.deleted_accounts.len();
        }
        let mut merged = Self {
            accounts: FastMap::with_capacity_and_hasher(acct_cap, ahash::RandomState::default()),
            storage: FastMap::with_capacity_and_hasher(stor_cap, ahash::RandomState::default()),
            contracts: FastMap::with_capacity_and_hasher(code_cap, ahash::RandomState::default()),
            deleted_accounts: FastSet::with_capacity_and_hasher(
                del_cap,
                ahash::RandomState::default(),
            ),
        };
        // Fold oldest to newest so newer writes override older ones and
        // deletions clear older storage before the same block's own writes.
        for layer in layers.iter().rev() {
            let d = layer.unwrap_diff_layer();
            if !d.deleted_accounts.is_empty() {
                if !merged.storage.is_empty() {
                    merged
                        .storage
                        .retain(|(addr, _), _| !d.deleted_accounts.contains(addr));
                }
                merged
                    .deleted_accounts
                    .extend(d.deleted_accounts.iter().copied());
            }
            for (k, v) in &d.accounts {
                merged.accounts.insert(*k, v.clone());
            }
            for (k, v) in &d.storage {
                merged.storage.insert(*k, *v);
            }
            for (k, v) in &d.contracts {
                merged.contracts.insert(*k, v.clone());
            }
        }
        if merged.is_empty() {
            Self::empty()
        } else {
            Arc::new(merged)
        }
    }

    /// Merge sub-segments ordered newest (`0`) to oldest (`len - 1`).
    fn from_segments(segments: &[Arc<Self>]) -> Arc<Self> {
        if segments.iter().all(|s| s.is_empty()) {
            return Self::empty();
        }
        let mut acct_cap = 0usize;
        let mut stor_cap = 0usize;
        let mut code_cap = 0usize;
        let mut del_cap = 0usize;
        for seg in segments {
            acct_cap += seg.accounts.len();
            stor_cap += seg.storage.len();
            code_cap += seg.contracts.len();
            del_cap += seg.deleted_accounts.len();
        }
        let mut merged = Self {
            accounts: FastMap::with_capacity_and_hasher(acct_cap, ahash::RandomState::default()),
            storage: FastMap::with_capacity_and_hasher(stor_cap, ahash::RandomState::default()),
            contracts: FastMap::with_capacity_and_hasher(code_cap, ahash::RandomState::default()),
            deleted_accounts: FastSet::with_capacity_and_hasher(
                del_cap,
                ahash::RandomState::default(),
            ),
        };
        for seg in segments.iter().rev() {
            if seg.is_empty() {
                continue;
            }
            if !seg.deleted_accounts.is_empty() {
                if !merged.storage.is_empty() {
                    merged
                        .storage
                        .retain(|(addr, _), _| !seg.deleted_accounts.contains(addr));
                }
                merged
                    .deleted_accounts
                    .extend(seg.deleted_accounts.iter().copied());
            }
            for (k, v) in &seg.accounts {
                merged.accounts.insert(*k, v.clone());
            }
            for (k, v) in &seg.storage {
                merged.storage.insert(*k, *v);
            }
            for (k, v) in &seg.contracts {
                merged.contracts.insert(*k, v.clone());
            }
        }
        if merged.is_empty() {
            Self::empty()
        } else {
            Arc::new(merged)
        }
    }
}

/// [`DiffLayer`] is the top layer of the linked list.
/// It stores the diff of the EVM.
#[derive(Debug)]
pub struct DiffLayer<T: StateTypes = RevmState> {
    pub block_info: Arc<BlockInfo>,
    pub block_diff: Arc<BlockStorageDiff>,
    pub accounts: FastMap<H256, Option<T::Account>>,
    pub storage: FastMap<(H256, H256), U256>,
    pub contracts: FastMap<H256, T::Code>,
    pub next: RwLock<Arc<LinkedDiffLayer<T>>>,
    pub(crate) deleted_accounts: FastSet<H256>,
    /// Monotonic 1-based depth from the chain's initial anchor, immutable for
    /// the lifetime of this layer and used to align cached 4/16/64-block
    /// segments across sliding `cap_diff_to_db` windows.
    chain_depth: usize,
    seg4: OnceLock<Arc<MergedDiffSegment<T>>>,
    seg16: OnceLock<Arc<MergedDiffSegment<T>>>,
    seg64: OnceLock<Arc<MergedDiffSegment<T>>>,
}

impl<T: StateTypes> From<(BlockInfo, BlockStorageDiff, Arc<LinkedDiffLayer<T>>)> for DiffLayer<T> {
    fn from(
        (block_info, block_diff, db): (BlockInfo, BlockStorageDiff, Arc<LinkedDiffLayer<T>>),
    ) -> Self {
        Self::new(block_info, block_diff, db)
    }
}

impl<T: StateTypes> Into<(BlockInfo, BlockStorageDiff)> for &DiffLayer<T> {
    fn into(self) -> (BlockInfo, BlockStorageDiff) {
        self.storage_diff()
    }
}

impl<T: StateTypes> DiffLayer<T> {
    pub fn new(
        block_info: BlockInfo,
        block_diff: BlockStorageDiff,
        next: Arc<LinkedDiffLayer<T>>,
    ) -> Self {
        Self::new_arc(block_info, Arc::new(block_diff), next)
    }

    pub(crate) fn new_arc(
        block_info: BlockInfo,
        block_diff: Arc<BlockStorageDiff>,
        next: Arc<LinkedDiffLayer<T>>,
    ) -> Self {
        let mut accounts = FastMap::with_capacity_and_hasher(
            block_diff.deleted_accounts.len() + block_diff.new_accounts.len(),
            ahash::RandomState::default(),
        );
        let slot_count: usize = block_diff.storage_diffs.iter().map(|d| d.diffs.len()).sum();
        let mut storage =
            FastMap::with_capacity_and_hasher(slot_count, ahash::RandomState::default());
        let mut contracts = FastMap::with_capacity_and_hasher(
            block_diff.new_codes.len(),
            ahash::RandomState::default(),
        );
        let mut deleted_accounts = FastSet::with_capacity_and_hasher(
            block_diff.deleted_accounts.len(),
            ahash::RandomState::default(),
        );
        for &del_account in block_diff.deleted_accounts.iter() {
            accounts.insert(del_account, None);
            deleted_accounts.insert(del_account);
        }
        for new_account in block_diff.new_accounts.iter() {
            let address = new_account.address;
            let account_info = T::account(new_account.clone());
            accounts.insert(address, Some(account_info));
        }
        for account_diff in block_diff.storage_diffs.iter() {
            let address = account_diff.address;
            for index_value in account_diff.diffs.iter() {
                storage.insert((address, index_value.index), index_value.value);
            }
        }
        for new_code in block_diff.new_codes.iter() {
            let code_hash = new_code.code_hash;
            let code = T::code(new_code.code.clone());
            contracts.insert(code_hash, code);
        }
        let chain_depth = match next.as_ref() {
            LinkedDiffLayer::DiffLayer(parent) => parent.chain_depth + 1,
            _ => 1,
        };
        Self {
            block_info: Arc::new(block_info),
            block_diff,
            accounts,
            storage,
            contracts,
            next: RwLock::new(next),
            deleted_accounts,
            chain_depth,
            seg4: OnceLock::new(),
            seg16: OnceLock::new(),
            seg64: OnceLock::new(),
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.storage.is_empty()
            && self.contracts.is_empty()
            && self.deleted_accounts.is_empty()
    }

    fn storage_diff(&self) -> (BlockInfo, BlockStorageDiff) {
        (
            self.block_info.as_ref().clone(),
            self.block_diff.as_ref().clone(),
        )
    }
}

/// One lookup unit in a [`FlattenedLayerView`]: either an unmerged tip/tail
/// [`DiffLayer`] or an epoch-aligned [`MergedDiffSegment`] (4, 16, or 64 blocks).
#[derive(Clone, Debug)]
pub(crate) enum ReadStep<T: StateTypes = RevmState> {
    Layer(Arc<LinkedDiffLayer<T>>),
    Segment(Arc<MergedDiffSegment<T>>),
}

impl<T: StateTypes> ReadStep<T> {
    #[inline]
    fn get_account(&self, address: &H256) -> Option<&Option<T::Account>> {
        match self {
            ReadStep::Layer(layer) => layer.unwrap_diff_layer().accounts.get(address),
            ReadStep::Segment(seg) => seg.accounts.get(address),
        }
    }

    #[inline]
    fn get_storage(&self, key: &(H256, H256)) -> Option<U256> {
        match self {
            ReadStep::Layer(layer) => {
                let d = layer.unwrap_diff_layer();
                if let Some(&value) = d.storage.get(key) {
                    Some(value)
                } else if !d.deleted_accounts.is_empty() && d.deleted_accounts.contains(&key.0) {
                    Some(U256::ZERO)
                } else {
                    None
                }
            }
            ReadStep::Segment(seg) => {
                if let Some(&value) = seg.storage.get(key) {
                    Some(value)
                } else if !seg.deleted_accounts.is_empty() && seg.deleted_accounts.contains(&key.0)
                {
                    Some(U256::ZERO)
                } else {
                    None
                }
            }
        }
    }

    #[inline]
    fn get_contract(&self, code_hash: &H256) -> Option<&T::Code> {
        match self {
            ReadStep::Layer(layer) => layer.unwrap_diff_layer().contracts.get(code_hash),
            ReadStep::Segment(seg) => seg.contracts.get(code_hash),
        }
    }
}

fn get_or_build_seg4<T: StateTypes>(
    layers: &[Arc<LinkedDiffLayer<T>>],
    start: usize,
) -> Arc<MergedDiffSegment<T>> {
    let head = layers[start].unwrap_diff_layer();
    debug_assert!(head.chain_depth.is_multiple_of(4));
    head.seg4
        .get_or_init(|| MergedDiffSegment::from_layers(&layers[start..start + 4]))
        .clone()
}

fn get_or_build_seg16<T: StateTypes>(
    layers: &[Arc<LinkedDiffLayer<T>>],
    start: usize,
) -> Arc<MergedDiffSegment<T>> {
    let head = layers[start].unwrap_diff_layer();
    debug_assert!(head.chain_depth.is_multiple_of(16));
    head.seg16
        .get_or_init(|| {
            let subs = [
                get_or_build_seg4(layers, start),
                get_or_build_seg4(layers, start + 4),
                get_or_build_seg4(layers, start + 8),
                get_or_build_seg4(layers, start + 12),
            ];
            MergedDiffSegment::from_segments(&subs)
        })
        .clone()
}

fn get_or_build_seg64<T: StateTypes>(
    layers: &[Arc<LinkedDiffLayer<T>>],
    start: usize,
) -> Arc<MergedDiffSegment<T>> {
    let head = layers[start].unwrap_diff_layer();
    debug_assert!(head.chain_depth.is_multiple_of(64));
    head.seg64
        .get_or_init(|| {
            let subs = [
                get_or_build_seg16(layers, start),
                get_or_build_seg16(layers, start + 16),
                get_or_build_seg16(layers, start + 32),
                get_or_build_seg16(layers, start + 48),
            ];
            MergedDiffSegment::from_segments(&subs)
        })
        .clone()
}

fn build_read_steps<T: StateTypes>(layers: &[Arc<LinkedDiffLayer<T>>]) -> Box<[ReadStep<T>]> {
    let len = layers.len();
    if len == 0 {
        return Box::new([]);
    }
    let mut steps = Vec::with_capacity(len.min(16));
    let mut i = 0usize;
    while i < len {
        let diff = layers[i].unwrap_diff_layer();
        let d = diff.chain_depth;
        if d.is_multiple_of(64) && i + 64 <= len {
            let seg = get_or_build_seg64(layers, i);
            if !seg.is_empty() {
                steps.push(ReadStep::Segment(seg));
            }
            i += 64;
        } else if d.is_multiple_of(16) && i + 16 <= len {
            let seg = get_or_build_seg16(layers, i);
            if !seg.is_empty() {
                steps.push(ReadStep::Segment(seg));
            }
            i += 16;
        } else if d.is_multiple_of(4) && i + 4 <= len {
            let seg = get_or_build_seg4(layers, i);
            if !seg.is_empty() {
                steps.push(ReadStep::Segment(seg));
            }
            i += 4;
        } else {
            if !diff.is_empty() {
                steps.push(ReadStep::Layer(layers[i].clone()));
            }
            i += 1;
        }
    }
    steps.into_boxed_slice()
}

/// Immutable read index over a linked diff-layer head.
///
/// The linked representation remains the source of truth for parent/fork/cap
/// topology. StateTree builds one of these views when it imports a block, and
/// every state handle for that block shares it through an Arc.
#[derive(Debug)]
pub(crate) struct FlattenedLayerView<T: StateTypes = RevmState> {
    /// Diff layers from the head (inclusive) down to the terminal layer
    /// (exclusive), ordered newest to oldest.
    layers: Box<[Arc<LinkedDiffLayer<T>>]>,
    /// Epoch-aligned merged read steps over `layers`, compressing 64..256
    /// single-block maps down to a handful of merged segments + tip layers.
    steps: Box<[ReadStep<T>]>,
    /// The layer the chain bottoms out in: CacheDiskLayer or Empty.
    terminal: Arc<LinkedDiffLayer<T>>,
}

impl<T: StateTypes> FlattenedLayerView<T> {
    pub(crate) fn build(memory_layer: Arc<LinkedDiffLayer<T>>) -> Arc<Self> {
        let mut layers = Vec::new();
        let mut cur = memory_layer;
        while let LinkedDiffLayer::DiffLayer(diff) = cur.as_ref() {
            let next = diff
                .next
                .read()
                .expect("Failed to acquire read lock on diff layer")
                .clone();
            layers.push(cur);
            cur = next;
        }
        let layers = layers.into_boxed_slice();
        let steps = build_read_steps(&layers);
        Arc::new(Self {
            layers,
            steps,
            terminal: cur,
        })
    }

    #[inline]
    pub(crate) fn head(&self) -> &Arc<LinkedDiffLayer<T>> {
        self.layers.first().unwrap_or(&self.terminal)
    }

    #[inline]
    pub(crate) fn layers(&self) -> &[Arc<LinkedDiffLayer<T>>] {
        &self.layers
    }

    #[inline]
    pub(crate) fn read_steps(&self) -> &[ReadStep<T>] {
        &self.steps
    }

    /// Pre-built view for the ancestor at `start` (`0` is `self.head()`),
    /// sharing the post-cap tail without walking `next` locks again.
    pub(crate) fn suffix(&self, start: usize) -> Arc<Self> {
        let layers: Box<[Arc<LinkedDiffLayer<T>>]> = self.layers[start..].into();
        let steps = build_read_steps(&layers);
        Arc::new(Self {
            layers,
            steps,
            terminal: self.terminal.clone(),
        })
    }

    pub(crate) fn empty() -> Arc<Self>
    where
        T: EmptyLayerView,
    {
        T::empty_layer_view()
    }

    #[cfg(test)]
    pub(crate) fn diff_layer_count(&self) -> usize {
        self.layers.len()
    }
}

/// One shared empty view per state type; statics cannot be generic.
pub(crate) trait EmptyLayerView: StateTypes {
    fn empty_layer_view() -> Arc<FlattenedLayerView<Self>>;
}

impl EmptyLayerView for RevmState {
    fn empty_layer_view() -> Arc<FlattenedLayerView<Self>> {
        static EMPTY: LazyLock<Arc<FlattenedLayerView>> =
            LazyLock::new(|| FlattenedLayerView::build(Arc::new(LinkedDiffLayer::Empty)));
        EMPTY.clone()
    }
}

impl EmptyLayerView for Evm2State {
    fn empty_layer_view() -> Arc<FlattenedLayerView<Self>> {
        static EMPTY: LazyLock<Arc<FlattenedLayerView<Evm2State>>> =
            LazyLock::new(|| FlattenedLayerView::build(Arc::new(LinkedDiffLayer::Empty)));
        EMPTY.clone()
    }
}

#[derive(Debug, Clone)]
pub struct HybridStateDB<DB, T: StateTypes = RevmState> {
    pub(crate) flattened: Arc<FlattenedLayerView<T>>,
    pub statedb: DB,
    /// `Some(h)` enables cache refill on miss, tagging the insert with
    /// `h` and only overwriting strictly-lower-tagged entries. `None`
    /// disables refill (metadata-only handles).
    pub cache_view_height: Option<u64>,
}

impl<DB, T: StateTypes> HybridStateDB<DB, T> {
    pub fn new(
        memory_layer: Arc<LinkedDiffLayer<T>>,
        statedb: DB,
        cache_view_height: Option<u64>,
    ) -> Self {
        let flattened = FlattenedLayerView::build(memory_layer);
        Self::from_flattened(flattened, statedb, cache_view_height)
    }

    pub(crate) fn from_flattened(
        flattened: Arc<FlattenedLayerView<T>>,
        statedb: DB,
        cache_view_height: Option<u64>,
    ) -> Self {
        Self {
            flattened,
            statedb,
            cache_view_height,
        }
    }
}

enum Positions {
    One(usize),
    Many(Vec<usize>),
}

impl Positions {
    #[inline]
    fn push(&mut self, pos: usize) {
        match self {
            Positions::One(first) => *self = Positions::Many(vec![*first, pos]),
            Positions::Many(list) => list.push(pos),
        }
    }
}

impl<DB: StateDB<T>, T: StateTypes> HybridStateDB<DB, T> {
    /// Shared walk for the batched reads: resolve each key through the
    /// segmented diff view and the shared cache first, fetch the remaining
    /// unique keys from the bottom DB in one batched call, refill the
    /// cache under the same strictly-higher-tag rule as the scalar
    /// paths, and restore input order (duplicates share one fetch).
    fn read_many_layered<K, V>(
        &self,
        keys: &[K],
        step_lookup: impl Fn(&ReadStep<T>, &K) -> Option<V>,
        cache_lookup: impl Fn(&CacheDiskLayer<T>, &K) -> Option<V>,
        cache_fill: impl Fn(&CacheDiskLayer<T>, &K, u64, &V),
        fetch_many: impl Fn(&[K]) -> Result<Vec<V>, DB::Error>,
    ) -> Result<Vec<V>, Error<DB::Error>>
    where
        K: Copy + Eq + std::hash::Hash,
        V: Clone + Default,
    {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let cache = match self.flattened.terminal.as_ref() {
            LinkedDiffLayer::CacheDiskLayer(cache) if cache.enabled => Some(cache),
            _ => None,
        };
        let steps = self.flattened.read_steps();
        let mut out: Vec<V> = vec![V::default(); keys.len()];
        let mut unresolved: Vec<K> = Vec::new();
        let mut unresolved_positions: Vec<Positions> = Vec::new();
        let mut key_to_idx: Option<FastMap<K, usize>> = None;
        'keys: for (pos, key) in keys.iter().enumerate() {
            for step in steps {
                if let Some(value) = step_lookup(step, key) {
                    out[pos] = value;
                    continue 'keys;
                }
            }
            if let Some(cache) = cache {
                if let Some(value) = cache_lookup(cache, key) {
                    out[pos] = value;
                    continue 'keys;
                }
            }
            let map = key_to_idx.get_or_insert_with(|| {
                FastMap::with_capacity_and_hasher(keys.len() - pos, ahash::RandomState::default())
            });
            match map.entry(*key) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    unresolved_positions[*entry.get()].push(pos);
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let idx = unresolved.len();
                    entry.insert(idx);
                    unresolved.push(*key);
                    unresolved_positions.push(Positions::One(pos));
                }
            }
        }
        if !unresolved.is_empty() {
            let fetched = fetch_many(&unresolved)?;
            debug_assert_eq!(fetched.len(), unresolved.len());
            for ((key, positions), value) in
                unresolved.iter().zip(unresolved_positions).zip(fetched)
            {
                if let (Some(cache), Some(h)) = (cache, self.cache_view_height) {
                    cache_fill(cache, key, h, &value);
                }
                match positions {
                    Positions::One(pos) => out[pos] = value,
                    Positions::Many(list) => {
                        if let Some((&last, rest)) = list.split_last() {
                            for &pos in rest {
                                out[pos] = value.clone();
                            }
                            out[last] = value;
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

impl<DB: StateDB<T>, T: StateTypes> StateDB<T> for HybridStateDB<DB, T> {
    type Error = Error<DB::Error>;

    /// The disk's slots and those the diff layers wrote, each read through
    /// the layers.
    fn storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, Self::Error> {
        let Some(disk) = self.statedb.storage_slots(address)? else {
            return Ok(None);
        };
        let mut candidates: std::collections::BTreeSet<H256> =
            disk.into_iter().map(|(slot, _)| slot).collect();
        for layer in self.flattened.layers.iter().rev() {
            let diff = layer.unwrap_diff_layer();
            if diff.deleted_accounts.contains(&address) {
                candidates.clear();
            }
            for account in diff
                .block_diff
                .storage_diffs
                .iter()
                .filter(|diff| diff.address == address)
            {
                candidates.extend(account.diffs.iter().map(|pair| pair.index));
            }
        }
        let mut slots = Vec::with_capacity(candidates.len());
        for slot in candidates {
            let value = self.storage(address, slot)?;
            if !value.is_zero() {
                slots.push((slot, value));
            }
        }
        Ok(Some(slots))
    }

    fn basic(&self, address: H256) -> Result<Option<T::Account>, Self::Error> {
        for step in self.flattened.read_steps() {
            if let Some(value) = step.get_account(&address) {
                return Ok(value.clone());
            }
        }
        match self.flattened.terminal.as_ref() {
            LinkedDiffLayer::CacheDiskLayer(cache) if cache.enabled => {
                match cache.accounts.get(&address) {
                    Some((_, value)) => Ok(value),
                    None => {
                        let res = self.statedb.basic(address)?;
                        if let Some(h) = self.cache_view_height {
                            refill(&cache.accounts, &cache.min_refill_height, address, h, res.clone());
                        }
                        Ok(res)
                    }
                }
            }
            _ => Ok(self.statedb.basic(address)?),
        }
    }

    fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error> {
        let key = (address, index);
        for step in self.flattened.read_steps() {
            if let Some(value) = step.get_storage(&key) {
                return Ok(value);
            }
        }
        match self.flattened.terminal.as_ref() {
            LinkedDiffLayer::CacheDiskLayer(cache) if cache.enabled => {
                match cache.get_storage(&key) {
                    Some(value) => Ok(value),
                    None => {
                        let res = self.statedb.storage(address, index)?;
                        if let Some(h) = self.cache_view_height {
                            refill(&cache.storages, &cache.min_refill_height, key, h, res);
                        }
                        Ok(res)
                    }
                }
            }
            _ => Ok(self.statedb.storage(address, index)?),
        }
    }

    fn code_by_hash(&self, code_hash: H256) -> Result<T::Code, Self::Error> {
        for step in self.flattened.read_steps() {
            if let Some(value) = step.get_contract(&code_hash) {
                return Ok(value.clone());
            }
        }
        Ok(self.statedb.code_by_hash(code_hash)?)
    }

    fn raw_code_by_hash(&self, code_hash: H256) -> Result<Bytes, Self::Error> {
        for step in self.flattened.read_steps() {
            if let Some(value) = step.get_contract(&code_hash) {
                return Ok(T::raw_code(value));
            }
        }
        Ok(self.statedb.raw_code_by_hash(code_hash)?)
    }

    fn basic_many(&self, addresses: &[H256]) -> Result<Vec<Option<T::Account>>, Self::Error> {
        self.read_many_layered(
            addresses,
            |step, key| step.get_account(key).cloned(),
            |cache, key| cache.accounts.get(key).map(|(_, value)| value),
            |cache, key, h, value| {
                refill(&cache.accounts, &cache.min_refill_height, *key, h, value.clone())
            },
            |keys| self.statedb.basic_many(keys),
        )
    }

    fn storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Self::Error> {
        self.read_many_layered(
            keys,
            |step, key| step.get_storage(key),
            |cache, key| cache.get_storage(key),
            |cache, key, h, value| {
                refill(&cache.storages, &cache.min_refill_height, *key, h, *value)
            },
            |keys| self.statedb.storage_many(keys),
        )
    }

    fn code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<T::Code>, Self::Error> {
        self.read_many_layered(
            code_hashes,
            |step, key| step.get_contract(key).cloned(),
            |_, _| None,
            |_, _, _, _| {},
            |keys| self.statedb.code_by_hash_many(keys),
        )
    }

    fn raw_code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, Self::Error> {
        self.read_many_layered(
            code_hashes,
            |step, key| step.get_contract(key).map(T::raw_code),
            |_, _| None,
            |_, _, _, _| {},
            |keys| self.statedb.raw_code_by_hash_many(keys),
        )
    }

    fn supports_batched_reads(&self) -> bool {
        self.statedb.supports_batched_reads()
    }

    fn block_hash(&self, number: u64) -> Result<H256, Self::Error> {
        if let Some(first) = self.flattened.layers.first() {
            let head_num = first.unwrap_diff_layer().block_info.header.number;
            if head_num >= number {
                if let Some(candidate) = self.flattened.layers.get((head_num - number) as usize) {
                    let diff = candidate.unwrap_diff_layer();
                    if diff.block_info.header.number == number {
                        return Ok(diff.block_info.header.hash);
                    }
                }
            }
        }
        for layer in self.flattened.layers.iter() {
            let diff = layer.unwrap_diff_layer();
            if diff.block_info.header.number == number {
                return Ok(diff.block_info.header.hash);
            }
        }
        match self.flattened.terminal.as_ref() {
            LinkedDiffLayer::CacheDiskLayer(cache) if cache.enabled => {
                match cache.block_hashes.get(&number) {
                    Some((_, value)) => Ok(value),
                    None => {
                        let res = self.statedb.block_hash(number)?;
                        if let Some(h) = self.cache_view_height {
                            refill(&cache.block_hashes, &cache.min_refill_height, number, h, res);
                        }
                        Ok(res)
                    }
                }
            }
            _ => Ok(self.statedb.block_hash(number)?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::BlockIndex;
    use leafage_evm_types::{
        AccountInfo, AccountStorageDiff, BlockId, Bytecode, IndexValuePair, NewAccount,
    };
    use std::sync::Mutex as StdMutex;

    #[derive(Debug, thiserror::Error)]
    #[error("mock error")]
    struct MockErr;
    impl revm::database_interface::DBErrorMarker for MockErr {}

    /// In-memory bottom DB recording committed diffs.
    #[derive(Debug, Default, Clone)]
    struct MockDB {
        inner: Arc<StdMutex<MockDBInner>>,
    }

    #[derive(Debug, Default)]
    struct MockDBInner {
        storage: HashMap<(H256, H256), U256>,
        accounts: HashMap<H256, Option<AccountInfo>>,
        last_block: Option<Arc<BlockInfo>>,
        reads: u64,
    }

    impl MockDB {
        fn reads(&self) -> u64 {
            self.inner.lock().unwrap().reads
        }
    }

    impl StateDB for MockDB {
        type Error = MockErr;
        fn basic(&self, address: H256) -> Result<Option<AccountInfo>, MockErr> {
            let mut inner = self.inner.lock().unwrap();
            inner.reads += 1;
            Ok(inner.accounts.get(&address).cloned().flatten())
        }
        fn code_by_hash(&self, _code_hash: H256) -> Result<Bytecode, MockErr> {
            self.inner.lock().unwrap().reads += 1;
            Ok(Bytecode::default())
        }
        fn storage(&self, address: H256, index: H256) -> Result<U256, MockErr> {
            let mut inner = self.inner.lock().unwrap();
            inner.reads += 1;
            Ok(inner
                .storage
                .get(&(address, index))
                .copied()
                .unwrap_or_default())
        }
        fn block_hash(&self, _number: u64) -> Result<H256, MockErr> {
            Ok(H256::ZERO)
        }
        fn storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, MockErr> {
            let inner = self.inner.lock().unwrap();
            Ok(Some(
                inner
                    .storage
                    .iter()
                    .filter(|((owner, _), value)| *owner == address && !value.is_zero())
                    .map(|((_, slot), value)| (*slot, *value))
                    .collect(),
            ))
        }
    }

    impl BlockContext for MockDB {
        type Error = MockErr;
        fn block_info_arc(&self) -> Result<Arc<BlockInfo>, MockErr> {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .last_block
                .clone()
                .unwrap_or_default())
        }
        fn state_diff_arc(&self) -> Result<Arc<BlockStorageDiff>, MockErr> {
            Ok(Arc::new(BlockStorageDiff::default()))
        }
    }

    impl EvmStorageWrite for MockDB {
        type Error = MockErr;
        fn update_block(
            &self,
            block_info: BlockInfo,
            block_diff: BlockStorageDiff,
        ) -> Result<(), MockErr> {
            let mut inner = self.inner.lock().unwrap();
            for &del in block_diff.deleted_accounts.iter() {
                inner.accounts.insert(del, None);
                inner.storage.retain(|(owner, _), _| *owner != del);
            }
            for account_diff in block_diff.storage_diffs.iter() {
                for iv in account_diff.diffs.iter() {
                    inner
                        .storage
                        .insert((account_diff.address, iv.index), iv.value);
                }
            }
            for account in block_diff.new_accounts.iter() {
                inner
                    .accounts
                    .insert(account.address, Some(account.clone().into()));
            }
            inner.last_block = Some(Arc::new(block_info));
            Ok(())
        }
        fn last_committed_block(&self) -> Result<Option<BlockInfo>, MockErr> {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .last_block
                .as_ref()
                .map(|b| b.as_ref().clone()))
        }
    }

    impl BlockIndex for MockDB {
        type Error = MockErr;
        fn get_block_by_id_arc(
            &self,
            _block_id: BlockId,
        ) -> Result<Option<Arc<BlockInfo>>, MockErr> {
            Ok(self.inner.lock().unwrap().last_block.clone())
        }
    }

    fn key(n: u64) -> H256 {
        let mut b = [0u8; 32];
        b[..8].copy_from_slice(&n.to_be_bytes());
        H256::from(b)
    }

    /// A chain of `depth` diff layers; layer `n` writes (addr, slot(n)) = n+1
    /// and account(n) with nonce n+1.
    fn build_chain(depth: u64) -> (Arc<LinkedDiffLayer>, H256) {
        let addr = key(0xabcd);
        let cache = Arc::new(LinkedDiffLayer::CacheDiskLayer(CacheDiskLayer::new(
            1000, 1000, 1000, 0, true,
        )));
        let mut prev = cache;
        for n in 0..depth {
            let mut diff = BlockStorageDiff::default();
            diff.storage_diffs.push(AccountStorageDiff {
                address: addr,
                diffs: vec![IndexValuePair {
                    index: key(1000 + n),
                    value: U256::from(n + 1),
                }],
            });
            diff.new_accounts.push(NewAccount {
                address: key(2000 + n),
                balance: U256::from(n + 1),
                nonce: n + 1,
                code_hash: H256::ZERO,
            });
            let mut info = BlockInfo::default();
            info.inner.header.hash = key(3000 + n);
            info.inner.header.inner.parent_hash = if n == 0 {
                H256::ZERO
            } else {
                key(3000 + n - 1)
            };
            info.inner.header.inner.number = n + 1;
            prev = Arc::new(LinkedDiffLayer::DiffLayer(DiffLayer::new(info, diff, prev)));
        }
        (prev, addr)
    }

    /// The slots listed through the layers: the disk's, less those a layer
    /// zeroed, plus those a layer set.
    #[test]
    fn storage_slots_merge_disk_and_layers() {
        let (top, addr) = build_chain(2);
        let mock = MockDB::default();
        {
            let mut inner = mock.inner.lock().unwrap();
            inner.storage.insert((addr, key(1)), U256::from(5));
            inner.storage.insert((addr, key(1000)), U256::from(9));
            inner.storage.insert((key(7), key(2)), U256::from(5));
        }
        // Layer 1 zeroes slot 1 over the disk.
        let mut diff = BlockStorageDiff::default();
        diff.storage_diffs.push(AccountStorageDiff {
            address: addr,
            diffs: vec![IndexValuePair {
                index: key(1),
                value: U256::ZERO,
            }],
        });
        let top = Arc::new(LinkedDiffLayer::DiffLayer(DiffLayer::new(
            BlockInfo::default(),
            diff,
            top,
        )));
        let db = HybridStateDB::new(top, mock, None);
        let mut slots = db.storage_slots(addr).unwrap().unwrap();
        slots.sort();
        assert_eq!(
            slots,
            vec![(key(1000), U256::from(1)), (key(1001), U256::from(2))]
        );
    }

    #[test]
    fn reads_resolve_from_correct_layer() {
        let (top, addr) = build_chain(4);
        let db = HybridStateDB::new(top, MockDB::default(), Some(0));

        for n in 0..4u64 {
            assert_eq!(db.storage(addr, key(1000 + n)).unwrap(), U256::from(n + 1));
            assert_eq!(db.basic(key(2000 + n)).unwrap().unwrap().nonce, n + 1);
        }
        // Absent key falls through to the bottom DB (zero).
        assert_eq!(db.storage(addr, key(9999)).unwrap(), U256::ZERO);
        assert!(db.basic(key(9999)).unwrap().is_none());
        // Block hashes resolve from layer metadata.
        assert_eq!(db.block_hash(3).unwrap(), key(3000 + 2));
    }

    /// Batched reads resolve through the same layers as the scalar
    /// reads, only fetch each unique unresolved key once, and refill
    /// the shared cache so later reads skip the bottom DB entirely.
    #[test]
    fn batched_reads_match_scalar_and_dedup() {
        let (top, addr) = build_chain(4);
        let mock = MockDB::default();
        {
            let mut inner = mock.inner.lock().unwrap();
            inner.storage.insert((addr, key(7000)), U256::from(70u64));
            let mut info = AccountInfo::default();
            info.nonce = 9;
            inner.accounts.insert(key(7001), Some(info));
        }
        let db = HybridStateDB::new(top, mock.clone(), Some(0));

        // diff-layer hit, bottom hit, missing key and a duplicate.
        let storage_keys = vec![
            (addr, key(1000)),
            (addr, key(7000)),
            (addr, key(9999)),
            (addr, key(7000)),
        ];
        let batched = db.storage_many(&storage_keys).unwrap();
        assert_eq!(batched[0], U256::from(1u64));
        assert_eq!(batched[1], U256::from(70u64));
        assert_eq!(batched[2], U256::ZERO);
        assert_eq!(batched[3], U256::from(70u64));
        // 7000 deduped to one bottom read, 9999 read once.
        assert_eq!(mock.reads(), 2);

        let addresses = vec![key(2000), key(7001), key(8888), key(7001)];
        let accounts = db.basic_many(&addresses).unwrap();
        assert_eq!(accounts[0].as_ref().unwrap().nonce, 1);
        assert_eq!(accounts[1].as_ref().unwrap().nonce, 9);
        assert!(accounts[2].is_none());
        assert_eq!(accounts[3].as_ref().unwrap().nonce, 9);
        assert_eq!(mock.reads(), 4);

        // Scalar reads agree and are now served from diff layers/cache.
        for (k, got) in storage_keys.iter().zip(&batched) {
            assert_eq!(*got, db.storage(k.0, k.1).unwrap());
        }
        for (a, got) in addresses.iter().zip(&accounts) {
            assert_eq!(*got, db.basic(*a).unwrap());
        }
        // The batch refilled the shared cache: no further bottom reads.
        let _ = db.storage_many(&storage_keys).unwrap();
        let _ = db.basic_many(&addresses).unwrap();
        assert_eq!(mock.reads(), 4);
    }

    /// With the shared cache disabled the batch goes straight to the
    /// bottom DB for unresolved keys and never touches the cache.
    #[test]
    fn batched_reads_bypass_disabled_cache() {
        let addr = key(0xabcd);
        let cache = Arc::new(LinkedDiffLayer::CacheDiskLayer(CacheDiskLayer::new(
            1000, 1000, 1000, 0, false,
        )));
        let mock = MockDB::default();
        mock.inner
            .lock()
            .unwrap()
            .storage
            .insert((addr, key(1)), U256::from(5u64));
        let db = HybridStateDB::new(cache, mock.clone(), None);

        let keys = vec![(addr, key(1)), (addr, key(1))];
        assert_eq!(
            db.storage_many(&keys).unwrap(),
            vec![U256::from(5u64), U256::from(5u64)]
        );
        // Deduped fetch, and repeated batches keep hitting the bottom DB.
        assert_eq!(mock.reads(), 1);
        let _ = db.storage_many(&keys).unwrap();
        assert_eq!(mock.reads(), 2);
    }

    #[test]
    fn handles_share_prebuilt_flattened_view() {
        let (top, addr) = build_chain(4);
        let flattened = FlattenedLayerView::build(top.clone());
        let first = HybridStateDB::from_flattened(flattened.clone(), MockDB::default(), Some(0));
        let second = HybridStateDB::from_flattened(flattened.clone(), MockDB::default(), Some(0));

        assert!(Arc::ptr_eq(&first.flattened, &flattened));
        assert!(Arc::ptr_eq(&second.flattened, &flattened));
        assert!(Arc::ptr_eq(flattened.head(), &top));
        assert_eq!(flattened.diff_layer_count(), 4);
        assert_eq!(first.storage(addr, key(1000)).unwrap(), U256::from(1));
        assert_eq!(second.storage(addr, key(1003)).unwrap(), U256::from(4));

        let empty_a = FlattenedLayerView::<RevmState>::empty();
        let empty_b = FlattenedLayerView::<RevmState>::empty();
        assert!(Arc::ptr_eq(&empty_a, &empty_b));
        assert_eq!(empty_a.diff_layer_count(), 0);
        assert!(matches!(empty_a.head().as_ref(), LinkedDiffLayer::Empty));

        let cache = Arc::new(LinkedDiffLayer::CacheDiskLayer(
            CacheDiskLayer::<RevmState>::new(1, 1, 1, 0, true),
        ));
        let cache_view = FlattenedLayerView::build(cache.clone());
        assert!(Arc::ptr_eq(cache_view.head(), &cache));
    }

    #[test]
    fn handle_stays_consistent_across_commit() {
        let (top, addr) = build_chain(4);
        let mock = MockDB::default();
        let before = HybridStateDB::new(top.clone(), mock.clone(), Some(0));

        // Committing the two oldest layers retargets the chain.
        let bottom = top
            .clone()
            .cap_diff_to_db(2, mock.clone())
            .expect("commit failed");
        assert_eq!(bottom, 2);

        // The pre-commit handle keeps returning identical values.
        for n in 0..4u64 {
            assert_eq!(
                before.storage(addr, key(1000 + n)).unwrap(),
                U256::from(n + 1)
            );
            assert_eq!(before.basic(key(2000 + n)).unwrap().unwrap().nonce, n + 1);
        }

        // A post-commit handle reads committed keys through the cache/db.
        let after = HybridStateDB::new(top, mock, Some(2));
        for n in 0..4u64 {
            assert_eq!(
                after.storage(addr, key(1000 + n)).unwrap(),
                U256::from(n + 1)
            );
            assert_eq!(after.basic(key(2000 + n)).unwrap().unwrap().nonce, n + 1);
        }
    }

    #[test]
    fn refill_keeps_the_highest_tag() {
        let cache: FastCache<u64, (u64, u64)> = new_fast_cache(16);
        let min_tag = AtomicU64::new(0);
        // Vacant: inserted.
        refill(&cache, &min_tag, 1, 5, 50);
        assert_eq!(cache.get(&1), Some((5, 50)));
        // Same or lower tag: kept.
        refill(&cache, &min_tag, 1, 5, 51);
        refill(&cache, &min_tag, 1, 4, 40);
        assert_eq!(cache.get(&1), Some((5, 50)));
        // Higher tag: replaced.
        refill(&cache, &min_tag, 1, 6, 60);
        assert_eq!(cache.get(&1), Some((6, 60)));

        // Once a newer commit advances `min_tag` to 10 (and even if key 4 is
        // evicted back to Vacant), an obsolete handle at tag 9 cannot re-insert.
        min_tag.store(10, Ordering::Release);
        refill(&cache, &min_tag, 4, 9, 90);
        assert_eq!(cache.get(&4), None);
        refill(&cache, &min_tag, 4, 10, 100);
        assert_eq!(cache.get(&4), Some((10, 100)));

        // A write-through landing while a refill holds the key's placeholder
        // wins; the refill is dropped.
        let EntryResult::Vacant(guard) =
            cache.entry(&2, Some(Duration::ZERO), |_, _| EntryAction::Retain(()))
        else {
            panic!("key 2 is vacant");
        };
        cache.insert(2, (9, 90));
        assert!(guard.insert((3, 30)).is_err());
        assert_eq!(cache.get(&2), Some((9, 90)));
        // Another refill of a key in flight is skipped, not blocked.
        let EntryResult::Vacant(guard) =
            cache.entry(&3, Some(Duration::ZERO), |_, _| EntryAction::Retain(()))
        else {
            panic!("key 3 is vacant");
        };
        refill(&cache, &min_tag, 3, 10, 70);
        drop(guard);
        assert_eq!(cache.get(&3), None);
    }

    #[test]
    fn segmented_chain_matches_expected_state_across_depths_and_suffixes() {
        // 135 blocks exercises seg64 * 2 + seg4 + 3 single tip layers, plus
        // overwrites across segment tiers and suffix() views.
        let depth = 135u64;
        let shared_addr = key(0xbeef);
        let hot_slot = key(0x9999);
        let cache = Arc::new(LinkedDiffLayer::CacheDiskLayer(CacheDiskLayer::new(
            1000, 1000, 1000, 0, true,
        )));
        let mut prev = cache;
        for n in 0..depth {
            let code_hash = key(5000 + n);
            let raw_code = Bytes::from(vec![0x60, (n & 0xff) as u8, 0x00]);
            let diff = BlockStorageDiff {
                new_accounts: vec![NewAccount {
                    address: key(2000 + (n % 50)),
                    balance: U256::from(n + 10),
                    nonce: n + 1,
                    code_hash,
                }],
                storage_diffs: vec![AccountStorageDiff {
                    address: shared_addr,
                    diffs: vec![
                        IndexValuePair {
                            index: key(1000 + n),
                            value: U256::from(n + 1),
                        },
                        IndexValuePair {
                            index: hot_slot,
                            value: U256::from(10_000 + n),
                        },
                    ],
                }],
                new_codes: vec![leafage_evm_types::NewCode {
                    code_hash,
                    code: raw_code,
                }],
                ..Default::default()
            };
            let info = BlockInfo {
                inner: leafage_evm_types::Block {
                    header: leafage_evm_types::Header {
                        hash: key(8000 + n),
                        inner: leafage_evm_types::RawHeader {
                            number: n + 1,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            prev = Arc::new(LinkedDiffLayer::DiffLayer(DiffLayer::new(info, diff, prev)));
        }

        let flattened = FlattenedLayerView::build(prev);
        // 135 = 3 tip singles (135,134,133) + seg4 (132..129) + 2 * seg64 (128..1) = 6 steps!
        assert!(flattened.read_steps().len() <= 8);
        let db = HybridStateDB::from_flattened(flattened.clone(), MockDB::default(), Some(0));

        assert_eq!(
            db.storage(shared_addr, hot_slot).unwrap(),
            U256::from(10_000 + depth - 1)
        );
        for n in 0..depth {
            assert_eq!(
                db.storage(shared_addr, key(1000 + n)).unwrap(),
                U256::from(n + 1)
            );
            assert_eq!(db.block_hash(n + 1).unwrap(), key(8000 + n));
            let expected_raw = Bytes::from(vec![0x60, (n & 0xff) as u8, 0x00]);
            assert_eq!(db.raw_code_by_hash(key(5000 + n)).unwrap(), expected_raw);
            assert_eq!(
                db.code_by_hash(key(5000 + n)).unwrap().original_bytes(),
                expected_raw
            );
        }
        let batch_slots: Vec<(H256, H256)> = [0u64, 15, 63, 64, 127, 134, 999]
            .into_iter()
            .map(|n| (shared_addr, key(1000 + n)))
            .collect();
        let got_many = db.storage_many(&batch_slots).unwrap();
        assert_eq!(
            got_many,
            vec![
                U256::from(1u64),
                U256::from(16),
                U256::from(64),
                U256::from(65),
                U256::from(128),
                U256::from(135),
                U256::ZERO,
            ]
        );
        let code_keys = vec![key(5000), key(5064), key(5134), key(5000)];
        let raw_many = db.raw_code_by_hash_many(&code_keys).unwrap();
        assert_eq!(raw_many[0], Bytes::from(vec![0x60, 0, 0x00]));
        assert_eq!(raw_many[1], Bytes::from(vec![0x60, 64, 0x00]));
        assert_eq!(raw_many[2], Bytes::from(vec![0x60, 134, 0x00]));
        assert_eq!(raw_many[3], raw_many[0]);

        // Suffix view at offset 20 (block 115) sees hot_slot at block 115 (n = 114).
        let suffix_db =
            HybridStateDB::from_flattened(flattened.suffix(20), MockDB::default(), Some(0));
        assert_eq!(
            suffix_db.storage(shared_addr, hot_slot).unwrap(),
            U256::from(10_000 + 114)
        );
        assert_eq!(
            suffix_db.storage(shared_addr, key(1000 + 120)).unwrap(),
            U256::ZERO
        );
    }

    #[test]
    fn deleted_account_clears_prior_storage_across_segments_and_commit() {
        let (addr, other) = (key(0xaa), key(0xbb));
        let (slot_a, slot_b, slot_c) = (key(1), key(2), key(3));
        let mock = MockDB::default();
        {
            let mut inner = mock.inner.lock().unwrap();
            inner.storage.insert((addr, slot_c), U256::from(99));
            inner.storage.insert((other, slot_a), U256::from(77));
        }

        let cache = Arc::new(LinkedDiffLayer::CacheDiskLayer(CacheDiskLayer::new(
            1000, 1000, 1000, 0, true,
        )));

        // Warm (addr, slot_c) = 99 into CacheDiskLayer at tag 0 before any deletions!
        let base_handle = HybridStateDB::new(cache.clone(), mock.clone(), Some(0));
        assert_eq!(
            base_handle.storage(addr, slot_c).unwrap(),
            U256::from(99u64)
        );

        let push = |prev: Arc<LinkedDiffLayer>, num: u64, diff: BlockStorageDiff| {
            let info = BlockInfo {
                inner: leafage_evm_types::Block {
                    header: leafage_evm_types::Header {
                        hash: key(9000 + num),
                        inner: leafage_evm_types::RawHeader {
                            number: num,
                            parent_hash: if num == 1 {
                                H256::ZERO
                            } else {
                                key(9000 + num - 1)
                            },
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            };
            Arc::new(LinkedDiffLayer::DiffLayer(DiffLayer::new(info, diff, prev)))
        };

        // Block 1: addr sets slot_a = 7, slot_b = 9.
        let b1 = push(
            cache,
            1,
            BlockStorageDiff {
                new_accounts: vec![NewAccount {
                    address: addr,
                    balance: U256::from(10),
                    nonce: 1,
                    code_hash: H256::ZERO,
                }],
                storage_diffs: vec![AccountStorageDiff {
                    address: addr,
                    diffs: vec![
                        IndexValuePair {
                            index: slot_a,
                            value: U256::from(7),
                        },
                        IndexValuePair {
                            index: slot_b,
                            value: U256::from(9),
                        },
                    ],
                }],
                ..Default::default()
            },
        );
        // Block 2: empty padding.
        let b2 = push(b1, 2, BlockStorageDiff::default());
        // Block 3: addr is deleted (no storage_diffs listed).
        let b3 = push(
            b2,
            3,
            BlockStorageDiff {
                deleted_accounts: vec![addr],
                ..Default::default()
            },
        );
        // Block 4 (seg4 boundary!): addr recreated, writes slot_b = 5 only.
        let b4 = push(
            b3.clone(),
            4,
            BlockStorageDiff {
                new_accounts: vec![NewAccount {
                    address: addr,
                    balance: U256::from(20),
                    nonce: 1,
                    code_hash: H256::ZERO,
                }],
                storage_diffs: vec![AccountStorageDiff {
                    address: addr,
                    diffs: vec![IndexValuePair {
                        index: slot_b,
                        value: U256::from(5),
                    }],
                }],
                ..Default::default()
            },
        );
        // Block 5: addr deleted AND writes slot_a = 11 in the same block.
        let b5 = push(
            b4.clone(),
            5,
            BlockStorageDiff {
                deleted_accounts: vec![addr],
                storage_diffs: vec![AccountStorageDiff {
                    address: addr,
                    diffs: vec![IndexValuePair {
                        index: slot_a,
                        value: U256::from(11),
                    }],
                }],
                ..Default::default()
            },
        );

        // At block 3: all slots of addr are 0, other account untouched.
        let h3 = HybridStateDB::new(b3, mock.clone(), Some(0));
        assert!(h3.basic(addr).unwrap().is_none());
        assert_eq!(
            h3.storage_many(&[
                (addr, slot_a),
                (addr, slot_b),
                (addr, slot_c),
                (other, slot_a)
            ])
            .unwrap(),
            vec![U256::ZERO, U256::ZERO, U256::ZERO, U256::from(77)]
        );
        assert!(h3.storage_slots(addr).unwrap().unwrap().is_empty());

        // At block 4 (merged seg4!): slot_a and slot_c remain 0, slot_b is 5.
        let h4 = HybridStateDB::new(b4, mock.clone(), Some(0));
        assert_eq!(h4.basic(addr).unwrap().unwrap().balance, U256::from(20));
        assert_eq!(h4.storage(addr, slot_a).unwrap(), U256::ZERO);
        assert_eq!(h4.storage(addr, slot_b).unwrap(), U256::from(5));
        assert_eq!(h4.storage(addr, slot_c).unwrap(), U256::ZERO);
        assert_eq!(
            h4.storage_slots(addr).unwrap().unwrap(),
            vec![(slot_b, U256::from(5))]
        );

        // At block 5: same-block write slot_a = 11 wins over deletion, slot_b/c cleared.
        let h5 = HybridStateDB::new(b5.clone(), mock.clone(), Some(0));
        assert_eq!(h5.storage(addr, slot_a).unwrap(), U256::from(11));
        assert_eq!(h5.storage(addr, slot_b).unwrap(), U256::ZERO);
        assert_eq!(h5.storage(addr, slot_c).unwrap(), U256::ZERO);

        // Commit blocks 1..=3 to CacheDiskLayer/MockDB (depth_limit = 2 retains b5, b4):
        // the stale pre-warmed (addr, slot_c) = 99 entry in CacheDiskLayer must be invalidated!
        let bottom = b5.clone().cap_diff_to_db(2, mock.clone()).unwrap();
        assert_eq!(bottom, 3);
        let post_commit = HybridStateDB::new(b5, mock, Some(3));
        assert_eq!(post_commit.storage(addr, slot_a).unwrap(), U256::from(11));
        assert_eq!(post_commit.storage(addr, slot_b).unwrap(), U256::ZERO);
        assert_eq!(post_commit.storage(addr, slot_c).unwrap(), U256::ZERO);
    }
}

impl<StateDB: BlockContext, T: StateTypes> BlockContext for HybridStateDB<StateDB, T> {
    type Error = Error<StateDB::Error>;

    fn block_info_arc(&self) -> Result<Arc<BlockInfo>, Self::Error> {
        match self.flattened.head().as_ref() {
            LinkedDiffLayer::DiffLayer(diff) => Ok(diff.block_info.clone()),
            LinkedDiffLayer::CacheDiskLayer(cache) => {
                let last_diff = cache.old_diff_layer_lock().clone();
                if let Some(last_diff) = last_diff {
                    return Ok(last_diff.unwrap_diff_layer().block_info.clone());
                }
                let res = self.statedb.block_info_arc()?;
                Ok(res)
            }
            LinkedDiffLayer::Empty => {
                let res = self.statedb.block_info_arc()?;
                Ok(res)
            }
        }
    }

    fn state_diff_arc(&self) -> Result<Arc<BlockStorageDiff>, Self::Error> {
        match self.flattened.head().as_ref() {
            LinkedDiffLayer::DiffLayer(diff) => Ok(diff.block_diff.clone()),
            LinkedDiffLayer::CacheDiskLayer(cache) => {
                let last_diff = cache.old_diff_layer_lock().clone();
                if let Some(last_diff) = last_diff {
                    return Ok(last_diff.unwrap_diff_layer().block_diff.clone());
                }
                let res = self.statedb.state_diff_arc()?;
                Ok(res)
            }
            LinkedDiffLayer::Empty => {
                let res = self.statedb.state_diff_arc()?;
                Ok(res)
            }
        }
    }
}
