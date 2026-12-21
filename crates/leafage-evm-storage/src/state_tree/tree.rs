use crate::db::{StateDBProvider, StateDBWrapper};
use crate::db_impl::StorageError;
use crate::interface::{
    BlockContext, BlockIndex, EvmStorageRead, EvmStorageWrite, RevmState, StateDB, StateTypes,
};
use crate::metrics::BLOCK_METRICS;
use crate::state_tree::error::Error;
use crate::state_tree::layer::{
    CacheDiskLayer, CommitDiffObserver, DiffLayer, EmptyLayerView, FlattenedLayerView,
    HybridStateDB, LinkedDiffLayer,
};
use arc_swap::ArcSwap;
use leafage_evm_types::{BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, H256};
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use tracing::{debug, info};

#[derive(Clone, Debug)]
pub struct StateTreeConfig {
    /// diff_tree_depth_limit is the max depth of the uncommitted diff tree.
    pub diff_tree_depth_limit: usize,
    pub account_cache_size: usize,
    pub storage_cache_size: usize,
    pub code_cache_size: usize,
    /// Whether the bottom CacheDiskLayer's caches are active. When false
    /// every read below the diff layers goes to the disk DB.
    pub enable_cache: bool,
}

impl StateTreeConfig {
    pub fn new(
        diff_tree_depth_limit: usize,
        account_cache_size: usize,
        storage_cache_size: usize,
        code_cache_size: usize,
        enable_cache: bool,
    ) -> Self {
        Self {
            diff_tree_depth_limit,
            account_cache_size,
            storage_cache_size,
            code_cache_size,
            enable_cache,
        }
    }
}

impl Default for StateTreeConfig {
    fn default() -> Self {
        Self {
            diff_tree_depth_limit: 64,
            account_cache_size: 1000000,
            storage_cache_size: 5000000,
            code_cache_size: 100000,
            enable_cache: true,
        }
    }
}

#[derive(Clone, Debug)]
struct StateIndex<T: StateTypes = RevmState> {
    /// Pre-built read view for the current head. The linked head inside the
    /// view remains available for extending the topology with a child block.
    latest: Arc<FlattenedLayerView<T>>,
    /// blockhash -> immutable read view for every in-memory block head.
    /// Each view owns O(depth) Arc pointers, so retaining a canonical window
    /// of `depth` heads costs O(depth^2) pointers; recent forks add O(depth)
    /// each until clear_diff_map prunes their height.
    hash_diff_map: HashMap<H256, Arc<FlattenedLayerView<T>>>,
    /// blocknum -> immutable read view for every in-memory canonical block head.
    num_diff_map: HashMap<u64, Arc<FlattenedLayerView<T>>>,
}

impl<T: StateTypes> StateIndex<T> {
    /// Remove diff heads lower than bottom_height from the next published
    /// snapshot. Readers continue using the previous immutable snapshot until
    /// the complete update is atomically published.
    fn clear_diff_map(&mut self, bottom_height: u64) {
        if bottom_height == 0 {
            return;
        }
        self.hash_diff_map
            .retain(|_, v| v.head().unwrap_diff_layer().block_info.header.number >= bottom_height);
        self.num_diff_map.retain(|num, _| *num >= bottom_height);
    }
}

/// [`StateTree`] is a tree structure that stores the state of the EVM.
pub struct StateTree<DB, T: StateTypes = RevmState> {
    /// One immutable, atomically-published snapshot keeps latest/by-hash/
    /// by-number mutually consistent and makes the RPC read side lock-free.
    index: ArcSwap<StateIndex<T>>,
    /// Serialize the copy-on-write publisher. Reads never acquire this lock.
    update_lock: Mutex<()>,
    /// Bottom CacheDiskLayer held directly so state_at() can read
    /// `committed_height` in O(1) instead of walking the diff chain.
    cache_layer: Arc<LinkedDiffLayer<T>>,
    /// config stores the config of the StateTree.
    config: StateTreeConfig,
    /// db is the underlying database.
    db: DB,
}

impl<DB, T: StateTypes> StateTree<DB, T> {
    pub fn get_config(&self) -> StateTreeConfig {
        self.config.clone()
    }

    /// Install a non-blocking observer notified whenever a canonical diff layer
    /// is committed to the underlying disk database.
    pub fn set_commit_observer(&self, observer: CommitDiffObserver) {
        if let Some(cache) = self.cache_layer.cache_layer() {
            cache.set_commit_observer(observer);
        }
    }

    /// Detach any commit observer so shutdown and drop release captured handles.
    pub fn clear_commit_observer(&self) {
        if let Some(cache) = self.cache_layer.cache_layer() {
            cache.clear_commit_observer();
        }
    }
}

impl<DB, T: StateTypes> Drop for StateTree<DB, T> {
    fn drop(&mut self) {
        self.clear_commit_observer();
    }
}

impl<DB, T: StateTypes> StateTree<DB, T> {

    /// Return up to `limit` newest uncommitted canonical `(block_number, diff)`
    /// pairs from the current head view, skipping empty bootstrap placeholders.
    pub fn recent_canonical_diffs(&self, limit: usize) -> Vec<(u64, Arc<BlockStorageDiff>)> {
        if limit == 0 {
            return Vec::new();
        }
        let latest = self.index.load_full().latest.clone();
        let mut out = Vec::new();
        for layer in latest.layers() {
            if out.len() >= limit {
                break;
            }
            let Some(diff_layer) = layer.diff_layer() else {
                continue;
            };
            let diff = &diff_layer.block_diff;
            if diff.new_accounts.is_empty()
                && diff.storage_diffs.is_empty()
                && diff.new_codes.is_empty()
                && diff.deleted_accounts.is_empty()
            {
                continue;
            }
            out.push((diff_layer.block_info.header.number, diff.clone()));
        }
        out
    }
}

impl<DB, T: StateTypes> StateTree<DB, T>
where
    DB: StateDBProvider,
{
    /// Persist advisory runtime caches on graceful shutdown.
    pub fn on_shutdown(&self) {
        self.db.on_shutdown();
    }
    pub fn new(db: DB, config: StateTreeConfig) -> Result<Self, Error<StorageError>> {
        let mut hash_diffs = HashMap::new();
        let mut num_diffs = HashMap::new();
        let latest_state = db
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
            .ok_or(Error::NoLatestBlockInDB)?;
        let info = latest_state.block_info()?;
        let cache_layer = Arc::new(LinkedDiffLayer::CacheDiskLayer(CacheDiskLayer::new(
            config.account_cache_size,
            config.storage_cache_size,
            config.code_cache_size,
            info.header.number,
            config.enable_cache,
        )));
        let bottom_layer = Arc::new(LinkedDiffLayer::DiffLayer(DiffLayer::new(
            info.clone(),
            BlockStorageDiff::default(),
            cache_layer.clone(),
        )));
        let bottom_view = FlattenedLayerView::build(bottom_layer);
        let latest_view = FlattenedLayerView::build(cache_layer.clone());
        info!(target:"storage", "init block info: {:?}", info);
        hash_diffs.insert(info.header.hash, bottom_view.clone());
        num_diffs.insert(info.header.number, bottom_view);
        Ok(Self {
            index: ArcSwap::from_pointee(StateIndex {
                latest: latest_view,
                hash_diff_map: hash_diffs,
                num_diff_map: num_diffs,
            }),
            update_lock: Mutex::new(()),
            cache_layer,
            config,
            db,
        })
    }
}

impl<DB, T: StateTypes> EvmStorageWrite for StateTree<DB, T>
where
    DB: StateDBProvider,
{
    type Error = Error<StorageError>;
    /// update_block updates the state of the StateTree.
    fn update_block(
        &self,
        block_info: BlockInfo,
        block_diff: BlockStorageDiff,
    ) -> Result<(), Self::Error> {
        self.update_block_arc(block_info, Arc::new(block_diff))
    }

    fn update_block_arc(
        &self,
        block_info: BlockInfo,
        block_diff: Arc<BlockStorageDiff>,
    ) -> Result<(), Self::Error> {
        let _update_guard = self.update_lock.lock().unwrap();
        let current_index = self.index.load_full();
        let latest_statedb = self
            .db
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
            .ok_or(Error::NoLatestBlockInDB)?;

        // Metadata-only; None disables refill.
        let latest_block_info =
            HybridStateDB::from_flattened(current_index.latest.clone(), &latest_statedb, None)
                .block_info()?;
        let should_publish_as_latest = block_info.header.number >= latest_block_info.header.number;

        let head_layer = if let Some(existing_view) =
            current_index.hash_diff_map.get(&block_info.header.hash)
        {
            if !should_publish_as_latest || latest_block_info.header.hash == block_info.header.hash
            {
                info!(target:"storage", "block {:?} already exists", block_info.header.hash);
                return Ok(());
            }
            existing_view.head().clone()
        } else {
            let parent_view = current_index
                .hash_diff_map
                .get(&block_info.header.parent_hash)
                .ok_or(Error::ParentBlockHashNotFound(
                    block_info.header.hash,
                    block_info.header.number,
                    block_info.header.parent_hash,
                ))?;

            let new_diff_layer = Arc::new(LinkedDiffLayer::DiffLayer(DiffLayer::new_arc(
                block_info.clone(),
                block_diff,
                parent_view.head().clone(),
            )));

            if !should_publish_as_latest {
                let new_view = FlattenedLayerView::build(new_diff_layer);
                let mut next_index = (*current_index).clone();
                next_index
                    .hash_diff_map
                    .insert(block_info.header.hash, new_view);
                self.index.store(Arc::new(next_index));
                info!(target:"storage", "import reorg block {:?} -> {:?}", block_info.header.number, latest_block_info.header.number);
                return Ok(());
            }
            new_diff_layer
        };

        BLOCK_METRICS.block_num.set(block_info.header.number as f64);
        BLOCK_METRICS
            .block_time
            .set(block_info.header.timestamp as f64);

        let bottom_height = head_layer
            .clone()
            .cap_diff_to_db(self.config.diff_tree_depth_limit, latest_statedb)?;

        // cap_diff_to_db may retarget the linked chain. Build the view
        // afterwards so indexes and latest publish the final topology.
        let new_view = FlattenedLayerView::build(head_layer);
        let mut next_index = (*current_index).clone();
        next_index
            .hash_diff_map
            .insert(block_info.header.hash, new_view.clone());
        next_index
            .num_diff_map
            .insert(block_info.header.number, new_view.clone());

        // Re-point ancestor heights along the newly published chain until it
        // meets the previous canonical chain (1 check in the sequential case).
        let mut reached_common_ancestor = false;
        for (idx, layer) in new_view.layers().iter().enumerate().skip(1) {
            let info = &layer.unwrap_diff_layer().block_info;
            let num = info.header.number;
            let hash = info.header.hash;
            let already_canonical = next_index
                .num_diff_map
                .get(&num)
                .and_then(|v| v.head().diff_layer())
                .is_some_and(|d| d.block_info.header.hash == hash);
            if already_canonical {
                reached_common_ancestor = true;
                break;
            }
            let ancestor_view = match next_index.hash_diff_map.get(&hash) {
                Some(v) if v.layers().len() == new_view.layers().len() - idx => v.clone(),
                _ => {
                    let trimmed = new_view.suffix(idx);
                    next_index.hash_diff_map.insert(hash, trimmed.clone());
                    trimmed
                }
            };
            next_index.num_diff_map.insert(num, ancestor_view);
        }

        if !reached_common_ancestor {
            if let Some(committed) = self
                .cache_layer
                .unwrap_cache_layer()
                .last_committed_diff_layer()
            {
                let info = &committed.unwrap_diff_layer().block_info;
                let num = info.header.number;
                let hash = info.header.hash;
                let already_canonical = next_index
                    .num_diff_map
                    .get(&num)
                    .and_then(|v| v.head().diff_layer())
                    .is_some_and(|d| d.block_info.header.hash == hash);
                if !already_canonical {
                    let committed_view = match next_index.hash_diff_map.get(&hash) {
                        Some(v) if v.layers().len() == 1 => v.clone(),
                        _ => {
                            let view = FlattenedLayerView::build(committed);
                            next_index.hash_diff_map.insert(hash, view.clone());
                            view
                        }
                    };
                    next_index.num_diff_map.insert(num, committed_view);
                }
            }
        }

        next_index.latest = new_view;
        debug!(target:"storage", "clear diff map bottom_height: {:?}", bottom_height);
        next_index.clear_diff_map(bottom_height);
        self.index.store(Arc::new(next_index));
        Ok(())
    }

    fn has_block(&self, hash: H256) -> bool {
        self.index.load().hash_diff_map.contains_key(&hash)
    }

    fn last_committed_block(&self) -> Result<Option<BlockInfo>, Self::Error> {
        let latest_statedb = self
            .db
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
            .ok_or(Error::NoLatestBlockInDB)?;
        let res = latest_statedb
            .block_info_arc()
            .map(|b| Some(b.as_ref().clone()))?;
        Ok(res)
    }
}

impl<DB, T: StateTypes> BlockIndex for StateTree<DB, T>
where
    DB: StateDBProvider + Sync + Send + 'static,
{
    type Error = Error<StorageError>;

    fn get_block_by_id_arc(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Arc<BlockInfo>>, Self::Error> {
        let index = self.index.load();
        let view = match block_id {
            BlockId::Hash(hash) => {
                if let Some(view) = index.hash_diff_map.get(&hash.block_hash).cloned() {
                    Ok(Some(view))
                } else {
                    Ok(None)
                }
            }
            BlockId::Number(number) => match number {
                BlockNumberOrTag::Latest | BlockNumberOrTag::Pending => {
                    Ok(Some(index.latest.clone()))
                }
                BlockNumberOrTag::Number(num) => {
                    if let Some(view) = index.num_diff_map.get(&num).cloned() {
                        Ok(Some(view))
                    } else {
                        Ok(None)
                    }
                }
                _ => Err(Error::UnsupportedBlockId(BlockId::Number(number))),
            },
        };
        match view {
            Ok(None) => {
                let statedb = self.db.state_at(block_id)?;
                match statedb {
                    Some(statedb) => Ok(Some(statedb.block_info_arc()?)),
                    None => Ok(None),
                }
            }
            Ok(Some(view)) => {
                if let LinkedDiffLayer::DiffLayer(layer) = view.head().as_ref() {
                    return Ok(Some(layer.block_info.clone()));
                }
                let statedb = self
                    .db
                    .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
                    .ok_or(Error::NoLatestBlockInDB)?;
                Ok(Some(
                    HybridStateDB::from_flattened(view, statedb, None).block_info_arc()?,
                ))
            }
            Err(e) => Err(e),
        }
    }
}

impl<DB, T: EmptyLayerView> EvmStorageRead<T> for StateTree<DB, T>
where
    DB: StateDBProvider + Send + Sync + Debug + 'static,
    StateDBWrapper<<DB as StateDBProvider>::StateDBReadWrite>: StateDB<T, Error = StorageError>,
{
    type Error = Error<StorageError>;
    type StateDB = HybridStateDB<StateDBWrapper<<DB as StateDBProvider>::StateDBReadWrite>, T>;

    fn state_at(&self, block_arg: BlockId) -> Result<Option<Self::StateDB>, Self::Error> {
        let index = self.index.load();
        let view = match block_arg {
            BlockId::Hash(hash) => {
                if let Some(view) = index.hash_diff_map.get(&hash.block_hash).cloned() {
                    Ok(Some(view))
                } else {
                    Ok(None)
                }
            }
            BlockId::Number(number) => match number {
                BlockNumberOrTag::Latest | BlockNumberOrTag::Pending => {
                    Ok(Some(index.latest.clone()))
                }
                BlockNumberOrTag::Number(num) => {
                    if let Some(view) = index.num_diff_map.get(&num).cloned() {
                        Ok(Some(view))
                    } else {
                        Ok(None)
                    }
                }
                _ => Err(Error::UnsupportedBlockId(BlockId::Number(number))),
            },
        };
        match view {
            Ok(None) => {
                let statedb = self.db.state_at(block_arg)?;
                match statedb {
                    Some(statedb) => Ok(Some(HybridStateDB::from_flattened(
                        FlattenedLayerView::empty(),
                        statedb,
                        None,
                    ))),
                    None => Ok(None),
                }
            }
            Ok(Some(view)) => {
                // Snapshot committed_height for refill tagging; `None`
                // when the cache is disabled so HybridStateDB skips
                // refill entirely.
                let cache_view_height = self.cache_layer.unwrap_cache_layer().cache_view_height();
                let statedb = self
                    .db
                    .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
                    .ok_or(Error::NoLatestBlockInDB)?;
                Ok(Some(HybridStateDB::from_flattened(
                    view,
                    statedb,
                    cache_view_height,
                )))
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_impl::MultiStorage;
    use crate::interface::StateDB;
    use leafage_evm_types::{AccountStorageDiff, IndexValuePair, U256};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn hash(byte: u8) -> H256 {
        H256::repeat_byte(byte)
    }

    fn block_info(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
        let mut info = BlockInfo::default();
        info.inner.header.hash = hash;
        info.inner.header.inner.number = number;
        info.inner.header.inner.parent_hash = parent_hash;
        info
    }

    fn single_slot_diff(addr: H256, slot: H256, value: u64) -> BlockStorageDiff {
        BlockStorageDiff {
            storage_diffs: vec![AccountStorageDiff {
                address: addr,
                diffs: vec![IndexValuePair {
                    index: slot,
                    value: U256::from(value),
                }],
            }],
            ..Default::default()
        }
    }

    fn open_test_tree<T: StateTypes>(
        label: &str,
        depth_limit: usize,
    ) -> (StateTree<MultiStorage, T>, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path =
            std::env::temp_dir().join(format!("leafage-{label}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_path);

        let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(
            block_info(0, hash(0xa0), H256::ZERO),
            BlockStorageDiff::default(),
        )
        .unwrap();

        let tree =
            StateTree::new(db, StateTreeConfig::new(depth_limit, 100, 100, 100, true)).unwrap();
        (tree, db_path)
    }

    fn hash_by_number(tree: &StateTree<MultiStorage>, number: u64) -> H256 {
        tree.get_block_by_id_arc(BlockId::Number(BlockNumberOrTag::Number(number)))
            .unwrap()
            .unwrap()
            .header
            .hash
    }

    fn head_hash(tree: &StateTree<MultiStorage>) -> H256 {
        tree.get_block_by_id_arc(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap()
            .header
            .hash
    }

    fn slot_at_number(tree: &StateTree<MultiStorage>, number: u64, addr: H256, slot: H256) -> U256 {
        tree.state_at(BlockId::Number(BlockNumberOrTag::Number(number)))
            .unwrap()
            .unwrap()
            .storage(addr, slot)
            .unwrap()
    }

    #[test]
    fn evm2_reads_native_types_from_layers_and_db() {
        use crate::interface::{Evm2State, EvmStorageWrapper};
        use alloy::primitives::keccak256;
        use evm2::evm::DatabaseRef as _;
        use leafage_evm_types::{Address, Bytes, NewAccount, NewCode};

        let (tree, db_path) = open_test_tree::<Evm2State>("evm2-reads", 1);
        let address = Address::repeat_byte(0x11);
        let code = Bytes::from(vec![0x60, 0x04, 0x56, 0xfe, 0x5b, 0x00]);
        let code_hash = keccak256(&code);
        let mut diff = single_slot_diff(
            keccak256(address),
            keccak256(U256::from(1).to_be_bytes::<32>()),
            9,
        );
        diff.new_accounts = vec![NewAccount {
            address: keccak256(address),
            balance: U256::from(7),
            nonce: 3,
            code_hash,
        }];
        diff.new_codes = vec![NewCode {
            code_hash,
            code: code.clone(),
        }];
        tree.update_block(block_info(1, hash(0xa1), hash(0xa0)), diff)
            .unwrap();

        let check = |tree: &StateTree<MultiStorage, Evm2State>| {
            let state = tree
                .state_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            let db = EvmStorageWrapper::new(state);
            let account = db.get_account(&address).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(7));
            assert_eq!(account.nonce, 3);
            assert_eq!(account.code_hash, code_hash);
            let read = db.get_code_by_hash(&code_hash).unwrap();
            assert_eq!(read.original_bytes(), code);
            assert_eq!(
                db.get_storage(&address, &U256::from(1)).unwrap(),
                U256::from(9)
            );
            assert!(db
                .get_account(&Address::repeat_byte(0x22))
                .unwrap()
                .is_none());
        };
        // Block 1 is still a diff layer.
        check(&tree);

        // With a depth of one, two more blocks push block 1 into the db.
        for (number, parent) in [(2, 0xa1), (3, 0xa2)] {
            tree.update_block(
                block_info(number, hash(0xa0 + number as u8), hash(parent)),
                BlockStorageDiff::default(),
            )
            .unwrap();
        }
        check(&tree);

        // A new tree on the same db reads block 1 from the db itself.
        drop(tree);
        let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
        let tree: StateTree<_, Evm2State> =
            StateTree::new(db, StateTreeConfig::new(1, 100, 100, 100, true)).unwrap();
        check(&tree);

        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }

    /// The evm2 account reads apply the OVM balance and zkSync account rules
    /// like the revm reads.
    #[test]
    fn evm2_account_rules_match_revm() {
        use crate::interface::{
            get_era_balance_key, get_era_code_key, get_era_nonce_key, get_ovm_balance_key,
            Evm2State, EvmStorageWrapper, RevmState, ERA_ACCOUNT_CODE_ADDRESS,
            ERA_BASE_TOKEN_ADDRESS, ERA_NONCE_HOLDER_ADDRESS,
        };
        use alloy::primitives::keccak256;
        use leafage_evm_types::{Address, Bytes, NewAccount, NewCode};
        use revm::DatabaseRef as _;

        let plain = Address::repeat_byte(0x11);
        let era = Address::repeat_byte(0x22);
        let ovm_only = Address::repeat_byte(0x33);
        let missing = Address::repeat_byte(0x44);
        let ovm_contract = keccak256(Address::repeat_byte(0xee));
        let code = Bytes::from(vec![0x60, 0x00, 0x56]);
        let code_hash = keccak256(&code);
        let slot = |contract: Address, key: H256, value: U256| AccountStorageDiff {
            address: keccak256(contract),
            diffs: vec![IndexValuePair {
                index: keccak256(key),
                value,
            }],
        };
        let mut diff = BlockStorageDiff {
            new_accounts: vec![NewAccount {
                address: keccak256(plain),
                balance: U256::from(5),
                nonce: 2,
                code_hash: H256::ZERO,
            }],
            new_codes: vec![NewCode {
                code_hash,
                code: code.clone(),
            }],
            storage_diffs: vec![
                slot(
                    ERA_BASE_TOKEN_ADDRESS,
                    get_era_balance_key(era),
                    U256::from(70),
                ),
                slot(
                    ERA_NONCE_HOLDER_ADDRESS,
                    get_era_nonce_key(era),
                    (U256::from(9) << 128) | U256::from(4),
                ),
                slot(
                    ERA_ACCOUNT_CODE_ADDRESS,
                    get_era_code_key(era),
                    U256::from_be_bytes(code_hash.0),
                ),
            ],
            ..Default::default()
        };
        for (address, balance) in [(plain, 8u64), (ovm_only, 12)] {
            diff.storage_diffs.push(AccountStorageDiff {
                address: ovm_contract,
                diffs: vec![IndexValuePair {
                    index: keccak256(get_ovm_balance_key(address)),
                    value: U256::from(balance),
                }],
            });
        }
        let (revm_tree, revm_path) = open_test_tree::<RevmState>("rules-revm", 4);
        let (evm2_tree, evm2_path) = open_test_tree::<Evm2State>("rules-evm2", 4);
        revm_tree
            .update_block(block_info(1, hash(0xa1), hash(0xa0)), diff.clone())
            .unwrap();
        evm2_tree
            .update_block(block_info(1, hash(0xa1), hash(0xa0)), diff)
            .unwrap();
        let latest = BlockId::Number(BlockNumberOrTag::Latest);
        let addresses = [plain, era, ovm_only, missing];
        for (ovm_address, zksync) in [(None, true), (Some(ovm_contract), false)] {
            let revm = EvmStorageWrapper {
                db: revm_tree.state_at(latest).unwrap().unwrap(),
                ovm_address,
                normalize_state_key: false,
                zksync,
            };
            let evm2 = EvmStorageWrapper {
                db: evm2_tree.state_at(latest).unwrap().unwrap(),
                ovm_address,
                normalize_state_key: false,
                zksync,
            };
            let batch = evm2.get_accounts(&addresses).unwrap();
            for (address, batched) in addresses.iter().zip(batch) {
                let expected = revm.basic_ref(*address).unwrap();
                let got = evm2::evm::DatabaseRef::get_account(&evm2, address).unwrap();
                let fields = |balance, nonce, code_hash| (balance, nonce, code_hash);
                let expected = expected.map(|a| fields(a.balance, a.nonce, a.code_hash));
                let as_fields = |a: Option<evm2::AccountInfo>| {
                    a.map(|a| fields(a.balance, a.nonce, a.code_hash))
                };
                assert_eq!(
                    as_fields(got.clone()),
                    expected,
                    "{address} zksync={zksync}"
                );
                assert_eq!(
                    as_fields(batched),
                    expected,
                    "{address} zksync={zksync} batched"
                );
                if zksync && *address == era {
                    assert_eq!(got.unwrap().code.unwrap().original_bytes(), code);
                }
            }
        }
        drop((revm_tree, evm2_tree));
        let _ = std::fs::remove_dir_all(&revm_path);
        let _ = std::fs::remove_dir_all(&evm2_path);
    }

    #[test]
    fn update_block_builds_one_post_cap_view_shared_by_all_reads() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "leafage-flattened-view-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&db_path);

        let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
        let genesis = block_info(0, hash(0xa0), H256::ZERO);
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(genesis, BlockStorageDiff::default())
        .unwrap();

        let tree: StateTree<_> =
            StateTree::new(db, StateTreeConfig::new(2, 100, 100, 100, true)).unwrap();
        tree.update_block(
            block_info(1, hash(0xa1), hash(0xa0)),
            BlockStorageDiff::default(),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            BlockStorageDiff::default(),
        )
        .unwrap();
        tree.update_block(
            block_info(3, hash(0xa3), hash(0xa2)),
            BlockStorageDiff::default(),
        )
        .unwrap();

        let index = tree.index.load();
        let latest = index.latest.clone();
        let by_hash = index.hash_diff_map.get(&hash(0xa3)).unwrap().clone();
        let by_number = index.num_diff_map.get(&3).unwrap().clone();
        assert!(Arc::ptr_eq(&latest, &by_hash));
        assert!(Arc::ptr_eq(&latest, &by_number));
        assert_eq!(latest.diff_layer_count(), 2);

        let latest_handle = tree
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap();
        let numbered_handle = tree
            .state_at(BlockId::Number(BlockNumberOrTag::Number(3)))
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&latest_handle.flattened, &latest));
        assert!(Arc::ptr_eq(&numbered_handle.flattened, &latest));

        // A lower-height fork is indexed with its own prebuilt view without
        // replacing the published latest view.
        tree.update_block(
            block_info(2, hash(0xb2), hash(0xa1)),
            BlockStorageDiff::default(),
        )
        .unwrap();
        let index = tree.index.load();
        let fork = index.hash_diff_map.get(&hash(0xb2)).unwrap().clone();
        assert!(!Arc::ptr_eq(&fork, &latest));
        assert_eq!(fork.diff_layer_count(), 2);
        assert!(Arc::ptr_eq(&index.latest, &latest));

        drop(numbered_handle);
        drop(latest_handle);
        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }

    /// The tree is on a branch that the chain abandoned two blocks ago: the
    /// canonical branch, applied oldest first, takes over the head.
    #[test]
    fn a_longer_branch_applied_from_its_fork_point_becomes_the_head() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let db_path =
            std::env::temp_dir().join(format!("leafage-branch-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&db_path);

        let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(
            block_info(0, hash(0xa0), H256::ZERO),
            BlockStorageDiff::default(),
        )
        .unwrap();
        let tree = StateTree::new(db, StateTreeConfig::new(16, 100, 100, 100, true)).unwrap();
        let head = |tree: &StateTree<MultiStorage>| {
            tree.state_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap()
                .block_info()
                .unwrap()
                .header
                .hash
        };
        let apply = |number, block, parent| {
            tree.update_block(
                block_info(number, hash(block), hash(parent)),
                BlockStorageDiff::default(),
            )
        };

        // The abandoned branch.
        apply(1, 0xb1, 0xa0).unwrap();
        apply(2, 0xb2, 0xb1).unwrap();
        assert!(tree.has_block(hash(0xa0)) && tree.has_block(hash(0xb2)));

        // The block after it is of the other branch, and has no parent here.
        assert!(!tree.has_block(hash(0xa2)));
        assert!(matches!(
            apply(3, 0xa3, 0xa2),
            Err(Error::ParentBlockHashNotFound(..))
        ));
        assert_eq!(head(&tree), hash(0xb2));

        apply(1, 0xa1, 0xa0).unwrap();
        assert_eq!(head(&tree), hash(0xb2));
        apply(2, 0xa2, 0xa1).unwrap();
        apply(3, 0xa3, 0xa2).unwrap();
        assert_eq!(head(&tree), hash(0xa3));
        assert!(tree.has_block(hash(0xa3)) && tree.has_block(hash(0xb2)));

        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }

    #[test]
    fn lower_height_fork_keeps_canonical_height_index_intact() {
        let (tree, db_path) = open_test_tree("side-fork", 16);
        let (addr, slot) = (hash(0x11), hash(0x22));

        tree.update_block(
            block_info(1, hash(0xa1), hash(0xa0)),
            single_slot_diff(addr, slot, 10),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            single_slot_diff(addr, slot, 20),
        )
        .unwrap();
        tree.update_block(
            block_info(3, hash(0xa3), hash(0xa2)),
            single_slot_diff(addr, slot, 30),
        )
        .unwrap();

        // Import side-branch blocks strictly below `latest` (height 3).
        tree.update_block(
            block_info(1, hash(0xb1), hash(0xa0)),
            single_slot_diff(addr, slot, 100),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xb2), hash(0xb1)),
            single_slot_diff(addr, slot, 200),
        )
        .unwrap();

        assert_eq!(head_hash(&tree), hash(0xa3));
        assert_eq!(hash_by_number(&tree, 1), hash(0xa1));
        assert_eq!(hash_by_number(&tree, 2), hash(0xa2));
        assert_eq!(hash_by_number(&tree, 3), hash(0xa3));
        assert_eq!(slot_at_number(&tree, 1, addr, slot), U256::from(10));
        assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(20));

        // Side-branch blocks remain reachable by explicit block hash.
        let fork_state = tree
            .state_at(BlockId::Hash(hash(0xb2).into()))
            .unwrap()
            .unwrap();
        assert_eq!(fork_state.block_info().unwrap().header.hash, hash(0xb2));
        assert_eq!(fork_state.storage(addr, slot).unwrap(), U256::from(200));

        drop(fork_state);
        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }

    #[test]
    fn reorg_a_to_b_to_a_with_new_head_restores_height_and_state_views() {
        for replay_cached_prefix in [true, false] {
            let (tree, db_path) = open_test_tree("aba-new-head", 16);
            let (addr, slot) = (hash(0x33), hash(0x44));

            // 1. Chain A arrives first: A1(1) -> A2(2).
            tree.update_block(
                block_info(1, hash(0xa1), hash(0xa0)),
                single_slot_diff(addr, slot, 11),
            )
            .unwrap();
            tree.update_block(
                block_info(2, hash(0xa2), hash(0xa1)),
                single_slot_diff(addr, slot, 12),
            )
            .unwrap();
            assert_eq!(head_hash(&tree), hash(0xa2));

            // 2. Chain B overtakes A: B1(1) -> B2(2) -> B3(3).
            tree.update_block(
                block_info(1, hash(0xb1), hash(0xa0)),
                single_slot_diff(addr, slot, 21),
            )
            .unwrap();
            // B1 alone (< 2) must not flip height 1 before B catches up.
            assert_eq!(hash_by_number(&tree, 1), hash(0xa1));

            tree.update_block(
                block_info(2, hash(0xb2), hash(0xb1)),
                single_slot_diff(addr, slot, 22),
            )
            .unwrap();
            tree.update_block(
                block_info(3, hash(0xb3), hash(0xb2)),
                single_slot_diff(addr, slot, 23),
            )
            .unwrap();
            assert_eq!(head_hash(&tree), hash(0xb3));
            assert_eq!(hash_by_number(&tree, 1), hash(0xb1));
            assert_eq!(hash_by_number(&tree, 2), hash(0xb2));
            assert_eq!(hash_by_number(&tree, 3), hash(0xb3));
            assert_eq!(slot_at_number(&tree, 1, addr, slot), U256::from(21));
            assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(22));

            // 3. Chain switches back to A: A1(1) -> A2(2) -> A3(3) -> A4(4).
            if replay_cached_prefix {
                tree.update_block(
                    block_info(1, hash(0xa1), hash(0xa0)),
                    single_slot_diff(addr, slot, 11),
                )
                .unwrap();
                tree.update_block(
                    block_info(2, hash(0xa2), hash(0xa1)),
                    single_slot_diff(addr, slot, 12),
                )
                .unwrap();
            }
            tree.update_block(
                block_info(3, hash(0xa3), hash(0xa2)),
                single_slot_diff(addr, slot, 13),
            )
            .unwrap();
            tree.update_block(
                block_info(4, hash(0xa4), hash(0xa3)),
                single_slot_diff(addr, slot, 14),
            )
            .unwrap();

            assert_eq!(head_hash(&tree), hash(0xa4));
            for (num, expected_hash, expected_val) in [
                (1, hash(0xa1), 11u64),
                (2, hash(0xa2), 12),
                (3, hash(0xa3), 13),
                (4, hash(0xa4), 14),
            ] {
                assert_eq!(
                    hash_by_number(&tree, num),
                    expected_hash,
                    "replay_cached_prefix={replay_cached_prefix}, height={num}"
                );
                let state = tree
                    .state_at(BlockId::Number(BlockNumberOrTag::Number(num)))
                    .unwrap()
                    .unwrap();
                assert_eq!(state.block_info().unwrap().header.hash, expected_hash);
                assert_eq!(state.storage(addr, slot).unwrap(), U256::from(expected_val));
                assert_eq!(state.block_hash(1).unwrap(), hash(0xa1));
            }

            drop(tree);
            let _ = std::fs::remove_dir_all(&db_path);
        }
    }

    #[test]
    fn reorg_a_to_b_to_a_equal_height_without_unseen_blocks_switches_head() {
        let (tree, db_path) = open_test_tree("aba-equal-height", 16);
        let (addr, slot) = (hash(0x55), hash(0x66));

        // 1. Chain A: A1(1) -> A2(2).
        tree.update_block(
            block_info(1, hash(0xa1), hash(0xa0)),
            single_slot_diff(addr, slot, 101),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            single_slot_diff(addr, slot, 102),
        )
        .unwrap();
        assert_eq!(head_hash(&tree), hash(0xa2));

        // 2. Equal-height reorg to B: B1(1) -> B2(2).
        tree.update_block(
            block_info(1, hash(0xb1), hash(0xa0)),
            single_slot_diff(addr, slot, 201),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xb2), hash(0xb1)),
            single_slot_diff(addr, slot, 202),
        )
        .unwrap();
        assert_eq!(head_hash(&tree), hash(0xb2));
        assert_eq!(hash_by_number(&tree, 1), hash(0xb1));
        assert_eq!(hash_by_number(&tree, 2), hash(0xb2));
        assert_eq!(slot_at_number(&tree, 1, addr, slot), U256::from(201));
        assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(202));

        // 3. Reorg back to A with NO unseen blocks: [A1(1), A2(2)] are both cached.
        tree.update_block(
            block_info(1, hash(0xa1), hash(0xa0)),
            single_slot_diff(addr, slot, 101),
        )
        .unwrap();
        // A1(1) < latest(2): head stays B2 until A2(2) arrives.
        assert_eq!(head_hash(&tree), hash(0xb2));
        assert_eq!(hash_by_number(&tree, 1), hash(0xb1));

        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            single_slot_diff(addr, slot, 102),
        )
        .unwrap();
        assert_eq!(head_hash(&tree), hash(0xa2));
        assert_eq!(hash_by_number(&tree, 1), hash(0xa1));
        assert_eq!(hash_by_number(&tree, 2), hash(0xa2));
        assert_eq!(slot_at_number(&tree, 1, addr, slot), U256::from(101));
        assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(102));

        // Duplicate delivery of current head or older ancestor is a no-op.
        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            BlockStorageDiff::default(),
        )
        .unwrap();
        tree.update_block(
            block_info(1, hash(0xb1), hash(0xa0)),
            BlockStorageDiff::default(),
        )
        .unwrap();
        assert_eq!(head_hash(&tree), hash(0xa2));
        assert_eq!(hash_by_number(&tree, 1), hash(0xa1));
        assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(102));

        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }

    #[test]
    fn reorg_across_cap_diff_to_db_keeps_committed_anchor_and_height_index_consistent() {
        let (tree, db_path) = open_test_tree("aba-cap-boundary", 2);
        let (addr, slot) = (hash(0x77), hash(0x88));

        // Advance A to height 3 with depth_limit = 2, committing A1(1) to disk.
        tree.update_block(
            block_info(1, hash(0xa1), hash(0xa0)),
            single_slot_diff(addr, slot, 1),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            single_slot_diff(addr, slot, 2),
        )
        .unwrap();
        tree.update_block(
            block_info(3, hash(0xa3), hash(0xa2)),
            single_slot_diff(addr, slot, 3),
        )
        .unwrap();
        assert_eq!(
            tree.last_committed_block().unwrap().unwrap().header.hash,
            hash(0xa1)
        );

        // Fork B directly off the just-committed anchor A1(1): B2(2) -> B3(3).
        tree.update_block(
            block_info(2, hash(0xb2), hash(0xa1)),
            single_slot_diff(addr, slot, 22),
        )
        .unwrap();
        tree.update_block(
            block_info(3, hash(0xb3), hash(0xb2)),
            single_slot_diff(addr, slot, 33),
        )
        .unwrap();
        assert_eq!(head_hash(&tree), hash(0xb3));
        assert_eq!(hash_by_number(&tree, 2), hash(0xb2));
        assert_eq!(hash_by_number(&tree, 3), hash(0xb3));
        assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(22));
        assert_eq!(slot_at_number(&tree, 3, addr, slot), U256::from(33));

        // Switch back to A via A4(4) (without re-sending A2/A3): commits A2(2)
        // at bottom_height = 2, which must also replace B2(2) in num_diff_map[2].
        tree.update_block(
            block_info(4, hash(0xa4), hash(0xa3)),
            single_slot_diff(addr, slot, 4),
        )
        .unwrap();
        assert_eq!(
            tree.last_committed_block().unwrap().unwrap().header.hash,
            hash(0xa2)
        );
        assert_eq!(head_hash(&tree), hash(0xa4));
        assert_eq!(hash_by_number(&tree, 2), hash(0xa2));
        assert_eq!(hash_by_number(&tree, 3), hash(0xa3));
        assert_eq!(hash_by_number(&tree, 4), hash(0xa4));
        assert_eq!(slot_at_number(&tree, 2, addr, slot), U256::from(2));
        assert_eq!(slot_at_number(&tree, 3, addr, slot), U256::from(3));
        assert_eq!(slot_at_number(&tree, 4, addr, slot), U256::from(4));

        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }

    #[test]
    fn commit_observer_and_recent_canonical_diffs_track_only_canonical_blocks() {
        let (tree, db_path) = open_test_tree::<RevmState>("commit-observer-tail", 2);
        let committed: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let committed = committed.clone();
            tree.set_commit_observer(Arc::new(move |block_num, _diff| {
                committed.lock().unwrap().push(block_num);
            }));
        }

        // Initial bootstrap diff layer is empty, so recent_canonical_diffs returns empty.
        assert!(tree.recent_canonical_diffs(8).is_empty());

        let (addr, slot) = (hash(0x51), hash(0x61));
        // Push canonical blocks 1 and 2 (depth_limit = 2 -> nothing committed yet).
        tree.update_block(
            block_info(1, hash(0xa1), hash(0xa0)),
            single_slot_diff(addr, slot, 11),
        )
        .unwrap();
        tree.update_block(
            block_info(2, hash(0xa2), hash(0xa1)),
            single_slot_diff(addr, slot, 22),
        )
        .unwrap();
        assert!(committed.lock().unwrap().is_empty());

        // Side-branch reorg block at height 2 (not published as latest if lower, or fork at 1):
        tree.update_block(
            block_info(1, hash(0xb1), hash(0xa0)),
            single_slot_diff(addr, slot, 99),
        )
        .unwrap();
        let tail = tree.recent_canonical_diffs(8);
        let tail_nums: Vec<u64> = tail.iter().map(|(n, _)| *n).collect();
        assert_eq!(tail_nums, vec![2, 1]);

        // Advancing to height 3 pushes canonical block 1 into CacheDiskLayer::commit.
        tree.update_block(
            block_info(3, hash(0xa3), hash(0xa2)),
            single_slot_diff(addr, slot, 33),
        )
        .unwrap();
        assert_eq!(*committed.lock().unwrap(), vec![1]);
        let tail_after: Vec<u64> = tree
            .recent_canonical_diffs(8)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(tail_after, vec![3, 2]);

        drop(tree);
        let _ = std::fs::remove_dir_all(&db_path);
    }
}
