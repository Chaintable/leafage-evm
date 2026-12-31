//! RocksDB database implementation for the archive storage.
//!
//! Data is stored in the following format:
//! ```text
//! +-------------------------+-------------------------+-------------------------+
//! |  LatestBlockHash        |  BlockHashToBlockInfo   |  BlockNumToBlockHash    |
//! +-------------------------+-------------------------+-------------------------+
//! |  AddressToAccount       |  AddressToStorage       |  HashToCode             |
//! +-------------------------+-------------------------+-------------------------+
//! ```
//! The `LatestBlockHash` column family stores the latest block hash.
//! The `BlockHashToBlockInfo` column family stores the block hash to block header maps.
//! The `BlockNumToBlockHash` column family stores the block number to block hash maps.
//! The `AddressToAccount` column family stores the (address,BlockNumber) to account maps.
//! The `AddressToStorage` column family stores the (address,index,BlockNumber) to storage maps.
//! The `HashToCode` column family stores the code hash to code maps.
//! The optional `BlockNumToBlockInfo` column family stores the block number to
//! block hash and header maps, see [`block_index`].
//! All [`U256`] are big-endian encoded.

//! ArchiveRocksDB is a RocksDB database implementation for the archive storage.
//! ArchiveRocksDB not support the following operations:
//! - `get_transaction_by_hash`
//! - `get_transaction_by_context`

use crate::db::{BlockIterator, LatestStateDBIterator, StateDBProvider, StateDBRead, StateDBWrite};
use crate::db_impl::archive_encoding::{
    decode_version_tail, encode_account_key, encode_block_num, encode_slim_account,
    encode_storage_key, inverted_block_encoding, set_inverted_block_encoding, STORAGE_KEY_LEN,
};
use crate::db_impl::error::Error;
use crate::db_impl::rocksdb_impl::sst::{
    ingest_external_file_options, sst_writer_options, SstSink,
};
use crate::metrics::STORAGE_METRICS;
use alloy::primitives::{keccak256, B64};
use alloy_rlp::{Decodable, Encodable};
use leafage_evm_types::{
    Block, BlockId, BlockInfo, BlockNumberOrTag, Bytes, Header, NewAccount, RawHeader, SlimAccount,
    H256, KECCAK256_EMPTY, U256,
};
use quick_cache::sync::Cache as QuickCache;
use quick_cache::Weighter;
use rocksdb::{
    AsRawPtr, BlockBasedOptions, BottommostLevelCompaction, Cache, ColumnFamily,
    ColumnFamilyDescriptor, CompactOptions, Direction, IteratorMode, Options, ReadOptions,
    SliceTransform, SstFileWriter, WriteBatch, WriteOptions, DB,
};
use std::env;
use std::fmt::{Debug, Display, Formatter};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;
use tracing::{debug, info, warn};

mod block_index;
mod iterator_tracker;
pub(crate) mod mmap;
mod rewind;
mod state_cache;
mod stats;
pub(crate) mod udt;
pub(crate) mod v4;
use block_index::BlockIndex;
use iterator_tracker::{
    next_statedb_id, IteratorTracker, SharedIterators, TimeoutFlag, DEFAULT_ITERATOR_TIMEOUT_SECS,
};
use state_cache::{CachedAccount, Entry, Lookup, MissReason, Probe, Span, StateCache, Table};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::LazyLock;

/// Global iterator tracker for StateDB instances
static ITERATOR_TRACKER: LazyLock<Arc<IteratorTracker>> = LazyLock::new(|| {
    let timeout_secs = std::env::var("ROCKSDB_ITERATOR_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_ITERATOR_TIMEOUT_SECS);

    let tracker = IteratorTracker::new(timeout_secs);

    if tracker.is_enabled() {
        info!(
            target: "rocksdb",
            timeout_secs = timeout_secs,
            "Initialized iterator tracker"
        );
        tracker.clone().start_monitor();
    }

    tracker
});

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StorageTypeColumn {
    // 1 -> block hash
    LatestBlockHash = 1,
    // block hash -> block header
    BlockHashToBlockInfo = 2,
    // block num -> block hash
    BlockNumToBlockHash = 3,
    // address || block num -> account
    AddressToAccount = 4,
    // address || storage index || block num -> storage
    AddressToStorage = 5,
    // code hash -> code
    HashToCode = 6,
    // block num -> block hash || block header (optional, see `block_index`)
    BlockNumToBlockInfo = 7,
    // A log of the blocks still only in the schema v4 memtable, in the
    // RocksDB that the first builds of schema v4 kept. Named here so that
    // such a RocksDB can be opened to move its block infos and code out.
    ArchiveV4Log = 8,
}

#[inline]
fn rocksdb_read_options() -> ReadOptions {
    let mut read_options = ReadOptions::default();
    read_options.set_verify_checksums(false);
    read_options
}

/// Turn RocksDB's per-thread perf counters off for the calling thread, once.
/// Nothing reads them, and RocksDB's default level counts on every block and
/// key a read visits. The level is thread-local, and reads run on whichever
/// blocking-pool thread picked up the request.
#[inline]
fn disable_perf_counters() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    DONE.with(|done| {
        if !done.get() {
            rocksdb::perf::set_perf_stats(rocksdb::perf::PerfStatsLevel::Disable);
            done.set(true);
        }
    });
}

/// Default entry count of the block-info cache (block hash -> header).
const DEFAULT_BLOCK_INFO_CACHE_ENTRIES: u64 = 65536;

/// Build the block-info cache honoring `ARCHIVE_BLOCK_INFO_CACHE` (entries;
/// `0` disables). Keyed by block hash, so an entry never goes stale. Every
/// request resolves its block through it.
fn build_block_info_cache() -> Option<QuickCache<H256, Arc<BlockInfo>>> {
    let entries = env::var("ARCHIVE_BLOCK_INFO_CACHE")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_BLOCK_INFO_CACHE_ENTRIES);
    if entries == 0 {
        info!(target = "rocksdb", "archive block info cache disabled");
        return None;
    }
    info!(
        target = "rocksdb",
        "archive block info cache enabled: {} entries", entries
    );
    Some(QuickCache::new(entries.try_into().unwrap_or(usize::MAX)))
}

/// Default weighted capacity (MB) of the content-addressed raw code cache.
/// Contracts resident in `AnalyzedCodeCache` (default 128 MB) are represented
/// here only by a lightweight per-DB membership marker (`CachedCode::AnalyzedRef`),
/// so this budget exclusively holds raw-only archive code payloads.
const DEFAULT_CODE_CACHE_MB: u64 = 64;

/// Approximate per-entry slot + key + metadata overhead for a zero-payload
/// membership marker in `QuickCache`.
const ANALYZED_REF_WEIGHT_BYTES: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq)]
enum CachedCode {
    /// Raw bytecode owned directly in this database's raw code cache.
    Raw(Bytes),
    /// Zero-payload database-local positive membership marker whose bytecode
    /// currently resides in the process-wide `AnalyzedCodeCache`.
    AnalyzedRef,
}

/// Weighs a cached code entry by its owned raw bytecode payload plus slot overhead.
#[derive(Clone, Copy)]
struct CodeWeighter;

impl Weighter<H256, CachedCode> for CodeWeighter {
    fn weight(&self, _: &H256, entry: &CachedCode) -> u64 {
        match entry {
            CachedCode::Raw(code) => (code.len() + std::mem::size_of::<H256>()) as u64,
            CachedCode::AnalyzedRef => ANALYZED_REF_WEIGHT_BYTES as u64,
        }
    }
}

type CodeCache = QuickCache<H256, CachedCode, CodeWeighter>;

/// Typical size of a cached contract, to size the code cache's table.
const TYPICAL_CODE_BYTES: u64 = 8 * 1024;

/// Build the code cache honoring `ARCHIVE_CODE_CACHE_MB` (`0` disables;
/// unset/unparsable falls back to [`DEFAULT_CODE_CACHE_MB`]). Weighted by
/// payload size (key + code bytes), so the capacity is a payload budget —
/// per-entry allocator and cache bookkeeping overhead sits on top of it.
fn build_code_cache() -> Option<CodeCache> {
    let mb = env::var("ARCHIVE_CODE_CACHE_MB")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_CODE_CACHE_MB);
    if mb == 0 {
        info!(
            target = "rocksdb",
            "archive code cache disabled (ARCHIVE_CODE_CACHE_MB=0)"
        );
        return None;
    }
    info!(target = "rocksdb", "archive code cache enabled: {}MB", mb);
    Some(crate::db::byte_weighted_cache(
        mb.saturating_mul(1024 * 1024),
        TYPICAL_CODE_BYTES,
        CodeWeighter,
    ))
}

/// Reserved key (stored in the `LatestBlockHash` CF) recording whether this
/// archive DB uses the inverted (descending) block-height key encoding. Lets
/// the node auto-detect the encoding at open time instead of relying solely on
/// the `--inverted-block-encoding` flag (which, if wrong, silently corrupts
/// reads). Value: a single byte, `1` = inverted, `0` = legacy. Absent = a
/// legacy DB, or one written before the marker existed.
const ENCODING_MARKER_KEY: &[u8] = b"leafage:block_encoding_inverted";

/// Format a duration (seconds) as `HhMMmSSs` for progress/ETA logs.
fn fmt_hms(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}h{:02}m{:02}s", s / 3600, (s % 3600) / 60, s % 60)
}

/// Debug aid for migration: when `MIGRATE_DEBUG_ADDR_HASH` is set to the
/// 32-byte keccak hash of an address (hex), the full-scan iterators log every
/// on-disk account/storage record whose key prefix matches — including the
/// versions they skip — so a wrong/missing slot after `db-migrate` can be
/// traced to what's actually on disk. Unset (the default) = no overhead.
///
/// e.g. for address 0x7C5f5A4bBd8fD63184577525326123B519429bDc:
///   MIGRATE_DEBUG_ADDR_HASH=0x21c8fc7a32bb7d551eeafa76d8b8cc19a740bc3854752dfd913af30e75e29d98
static MIGRATE_DEBUG_ADDR_HASH: LazyLock<Option<[u8; 32]>> = LazyLock::new(|| {
    let s = std::env::var("MIGRATE_DEBUG_ADDR_HASH").ok()?;
    match H256::from_str(s.trim()) {
        Ok(h) => {
            debug!(target: "migrate_debug", "storage/account record logging enabled for addr_hash {}", h);
            Some(h.0)
        }
        Err(e) => {
            warn!(target: "migrate_debug", "invalid MIGRATE_DEBUG_ADDR_HASH {:?}: {}", s, e);
            None
        }
    }
});

/// Decode the block height from a versioned key's trailing 32-byte tail,
/// honoring the current (ascending/descending) encoding. For logging only.
#[inline]
fn debug_decode_block_num(key_tail: &[u8]) -> u64 {
    // tail is 32 bytes; the u64 lives in its last 8 bytes (big-endian).
    let raw = u64::from_be_bytes(key_tail[24..32].try_into().unwrap());
    if inverted_block_encoding() {
        u64::MAX - raw
    } else {
        raw
    }
}

/// Whether a versioned key's trailing height is the legacy `u64::MAX`
/// dual-write "latest" sentinel.
///
/// The original archive backend ("add archive support", #1) wrote each account/
/// slot twice: a historical record at `address(‖slot) ‖ block_num` and a
/// latest-pointer at `address(‖slot) ‖ u64::MAX`. #104 removed the dual write
/// (latest reads use the real head + `seek_for_prev`) but never deleted the
/// sentinels already on disk. In a full scan those `u64::MAX` rows sort *after*
/// every real version and would otherwise be mistaken for the newest record —
/// and they are stale for anything modified after the #104 upgrade. The
/// latest-state iterators must therefore ignore them.
///
/// `key_tail` is the full 32-byte version tail; the height is its last 8 bytes
/// (big-endian). Only meaningful under legacy ascending encoding: in inverted
/// mode a raw-`MAX` tail is the legitimate encoding of block 0 (genesis), and
/// inverted DBs (post-#162) never carried dual-write sentinels anyway — callers
/// gate on `!inverted_block_encoding()`.
#[inline]
fn is_dual_write_sentinel_tail(key_tail: &[u8]) -> bool {
    u64::from_be_bytes(key_tail[24..32].try_into().unwrap()) == u64::MAX
}

impl StorageTypeColumn {
    fn to_str(&self) -> &'static str {
        match self {
            StorageTypeColumn::LatestBlockHash => "1",
            StorageTypeColumn::BlockHashToBlockInfo => "2",
            StorageTypeColumn::BlockNumToBlockHash => "3",
            StorageTypeColumn::AddressToAccount => "4",
            StorageTypeColumn::AddressToStorage => "5",
            StorageTypeColumn::HashToCode => "6",
            StorageTypeColumn::BlockNumToBlockInfo => "7",
            StorageTypeColumn::ArchiveV4Log => "8",
        }
    }

    fn to_display(&self) -> &'static str {
        match self {
            StorageTypeColumn::LatestBlockHash => "LatestBlockHash",
            StorageTypeColumn::BlockHashToBlockInfo => "BlockHashToBlockInfo",
            StorageTypeColumn::BlockNumToBlockHash => "BlockNumToBlockHash",
            StorageTypeColumn::AddressToAccount => "AddressToAccount",
            StorageTypeColumn::AddressToStorage => "AddressToStorage",
            StorageTypeColumn::HashToCode => "HashToCode",
            StorageTypeColumn::BlockNumToBlockInfo => "BlockNumToBlockInfo",
            StorageTypeColumn::ArchiveV4Log => "ArchiveV4Log",
        }
    }
}

impl Display for StorageTypeColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_display())
    }
}

#[derive(Debug)]
pub(super) struct DataBaseInner {
    _cols: Vec<(StorageTypeColumn, NonNull<ColumnFamily>)>,
    db: DB,
}

/// The archive's RocksDB. A schema v4 archive has none: every path that
/// reaches for it there is a bug, and panics.
#[derive(Clone, Debug)]
struct Rocks(Option<Arc<DataBaseInner>>);

impl Rocks {
    /// Borrow the underlying RocksDB instance.
    fn get(&self) -> &DB {
        &self.0.as_ref().expect("a schema v4 archive has no RocksDB").db
    }

    /// Clone the `Arc<DataBaseInner>` keepalive for iterators that outlive `&self`.
    fn arc(&self) -> Arc<DataBaseInner> {
        self.0
            .as_ref()
            .expect("a schema v4 archive has no RocksDB")
            .clone()
    }
}

impl std::ops::Deref for Rocks {
    type Target = DB;

    fn deref(&self) -> &DB {
        self.get()
    }
}

#[derive(Debug)]
pub struct DataBaseRef {
    db: Rocks,
    /// Content-addressed code cache (code_hash → code), shared by every state
    /// handle regardless of block height. `code_hash` is keccak256(code), so
    /// an entry can never go stale and needs no invalidation — unlike
    /// accounts/storage, whose height-versioned reads cannot be cached this
    /// way. Historical reads bypass the `StateTree` caches entirely, so
    /// without this every `getAddressCode`/multicall at an old height pays a
    /// HashToCode disk get + zstd decode even for hot contracts. `None` =
    /// disabled via `ARCHIVE_CODE_CACHE_MB=0`.
    code_cache: Option<CodeCache>,
    /// Block hash -> block info. A hash names one block, so entries never go
    /// stale; rewound blocks stay cached to serve requests for fork blocks.
    /// `None` = disabled via `ARCHIVE_BLOCK_INFO_CACHE=0`.
    block_info_cache: Option<QuickCache<H256, Arc<BlockInfo>>>,
    /// Hash -> number of the canonical blocks, when block infos are in
    /// `BlockNumToBlockInfo` (see [`block_index`]).
    block_index: Option<Arc<BlockIndex>>,
    /// Cross-request account/storage read cache, see [`StateCache`]. Only
    /// built for a serving node (not bulk load or maintenance).
    state_cache: Option<StateCache>,
    /// Schema v3: account/storage versions keyed by a user-defined timestamp
    /// (see [`udt`]), read with timestamped point lookups.
    udt: bool,
    /// Schema v4: everything is in the files of this store (see [`v4`]),
    /// and there is no RocksDB.
    v4: Option<v4::Store>,
}

pub struct ArchiveRocksDBWriteBatch {
    inner: WriteBatch,
    account_writes: Vec<([u8; 64], Vec<u8>)>,
    storage_writes: Vec<([u8; 96], [u8; 32])>,
    /// When true, the underlying `write_opt` is called with `sync=true`,
    /// forcing fsync of the WAL segment for this batch before returning.
    /// Used by archive ingest at checkpoint boundaries to make the resume
    /// pointer durable without paying for fsync on every commit.
    sync: bool,
    /// Highest block this batch writes a version or block hash at; the
    /// state cache's head moves to it once the batch is committed.
    max_block: Option<u64>,
    /// The blocks whose infos are written to `BlockNumToBlockInfo`.
    block_infos: Vec<(H256, u32)>,
    /// Schema v4, which has no RocksDB to put them in: the block hashes,
    /// block infos, codes and head pointer of the batch.
    v4_hashes: Vec<(u64, H256)>,
    v4_infos: Vec<(u64, H256, Vec<u8>)>,
    v4_codes: Vec<(H256, Bytes)>,
    v4_head: Option<H256>,
}

impl ArchiveRocksDBWriteBatch {
    fn new() -> Self {
        Self {
            inner: WriteBatch::default(),
            account_writes: Vec::new(),
            storage_writes: Vec::new(),
            sync: false,
            max_block: None,
            block_infos: Vec::new(),
            v4_hashes: Vec::new(),
            v4_infos: Vec::new(),
            v4_codes: Vec::new(),
            v4_head: None,
        }
    }

    #[inline]
    fn note_block(&mut self, block_num: u64) {
        self.max_block = Some(self.max_block.map_or(block_num, |m| m.max(block_num)));
    }

    /// Mark this batch as a sync commit: fsync the WAL before `commit()`
    /// returns. Without this, the WAL append is buffered and a power loss
    /// could lose the most recent commits.
    pub fn set_sync(&mut self, sync: bool) {
        self.sync = sync;
    }

    /// Append pre-encoded account writes to the deferred cache. `None` is
    /// treated as a deletion (stored as empty bytes), matching the encoding
    /// used by [`StateDBWrite::write_account`].
    #[inline]
    pub fn extend_account_writes<I>(&mut self, items: I)
    where
        I: IntoIterator<Item = ([u8; 64], Option<Vec<u8>>)>,
    {
        self.account_writes
            .extend(items.into_iter().map(|(k, v)| (k, v.unwrap_or_default())));
    }

    /// Append pre-encoded storage writes to the deferred cache.
    #[inline]
    pub fn extend_storage_writes<I>(&mut self, items: I)
    where
        I: IntoIterator<Item = ([u8; 96], [u8; 32])>,
    {
        self.storage_writes.extend(items);
    }
}

impl Drop for DataBaseRef {
    fn drop(&mut self) {
        // The database lock also covers the block index file.
        if let Some(index) = &self.block_index {
            index.wait_saved();
        }
        // Schema v4: what the memtable holds is not written out; the next
        // open is at the last flushed block.
        if self.v4.take().is_some() {
            return;
        }
        // Flush every named CF. See `DataBaseRef::flush` for why `db.flush()`
        // alone is insufficient.
        self.flush().unwrap();
    }
}

unsafe impl Send for DataBaseInner {}
unsafe impl Sync for DataBaseInner {}

/// Compression type for column families
#[derive(Clone, Copy)]
enum CfCompression {
    /// No compression — only used for tiny CFs where the encode CPU isn't worth it.
    None,
    /// LZ4 across all levels. Default policy for medium-sized CFs.
    Lz4,
    /// LZ4 at shallow levels, ZSTD with dict at deep levels. Best ratio for code-like blobs.
    Zstd,
}

/// `ROCKSDB_OPTIMIZE_FILTERS_FOR_HITS=1|true`: point lookups skip the filter
/// of the last level, which holds most keys and most filter bytes. Lookups of
/// keys present there save a filter block read; lookups of absent keys read
/// an index and a data block instead. It applies to existing files at once,
/// but files compacted into the last level while it is on get no filter, and
/// keep none if it is turned off until they are rewritten.
static OPTIMIZE_FILTERS_FOR_HITS: LazyLock<bool> = LazyLock::new(|| {
    let on = matches!(
        env::var("ROCKSDB_OPTIMIZE_FILTERS_FOR_HITS").as_deref(),
        Ok("1" | "true" | "TRUE")
    );
    if on {
        info!(
            target = "rocksdb",
            "archive optimize_filters_for_hits enabled"
        );
    }
    on
});

#[inline]
#[allow(clippy::too_many_arguments)]
fn rocksdb_column_options(
    shared_cache: &Cache,
    block_size: usize,
    fixed_prefix_size: usize,
    disable_auto_compactions: bool,
    compression: CfCompression,
    bulk_load: bool,
    archive_zstd_compression: bool,
    udt: bool,
) -> Options {
    // A schema v3 versioned CF keys versions by a u64 user-defined timestamp
    // (the block); the comparator is fixed when the CF is created.
    let mut cf_opts = if udt {
        udt::base_cf_options()
    } else {
        Options::default()
    };
    cf_opts.set_max_total_wal_size(1 << 28); // e.g., 256MB
    cf_opts.set_keep_log_file_num(2);
    cf_opts.set_level_compaction_dynamic_level_bytes(true);
    if fixed_prefix_size != 0 {
        cf_opts.set_prefix_extractor(SliceTransform::create_fixed_prefix(fixed_prefix_size));
        cf_opts.set_memtable_prefix_bloom_ratio(0.1);
    }
    if udt {
        // Point Get on the key without its timestamp: whole-key filters.
        cf_opts.set_memtable_whole_key_filtering(true);
        cf_opts.set_memtable_prefix_bloom_ratio(0.1);
    }
    let mut block_opts = BlockBasedOptions::default();

    // Use the shared cache for this column family
    block_opts.set_block_cache(shared_cache);
    block_opts.set_block_size(block_size);
    block_opts.set_cache_index_and_filter_blocks(true);
    block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
    block_opts.set_pin_top_level_index_and_filter(true);
    // Hybrid ribbon filter: same 10-bits/key-equivalent FP rate as the
    // previous bloom at ~30% less filter memory. Levels below 1 (i.e. L0,
    // where build speed matters on the flush path) keep plain bloom; deeper
    // levels — holding nearly all filter bytes — use ribbon, whose higher
    // build cost lands on background compaction. Old SSTs with bloom filters
    // remain readable; new filters appear as compaction rewrites files.
    block_opts.set_hybrid_ribbon_filter(10.0, 1);
    // Size filters to land on allocator bin boundaries (jemalloc) instead of
    // wasting the slack — a few percent less filter memory for free.
    block_opts.set_optimize_filters_for_memory(true);
    if fixed_prefix_size != 0 {
        // The versioned CFs (AddressToAccount, AddressToStorage) are only
        // ever read via prefix Seek — never point Get — so whole-key filter
        // entries can never be consulted. Keeping only the prefix entries
        // roughly halves the filter size. CFs without a prefix extractor
        // (HashToCode etc.) are read via Get and keep whole-key filtering.
        block_opts.set_whole_key_filtering(false);
    }
    block_opts.set_index_type(rocksdb::BlockBasedIndexType::TwoLevelIndexSearch);
    block_opts.set_partition_filters(true);
    block_opts.set_metadata_block_size(4096);
    cf_opts.set_block_based_table_factory(&block_opts);
    cf_opts.optimize_level_style_compaction(1 << 28); // e.g., 256MB
    cf_opts.set_max_compaction_bytes(2 * 1024 * 1024 * 1024); // 2GB
                                                              // Allow the writer to roll into a fresh memtable while older ones are
                                                              // still being flushed (default is 2). Helps under sustained write load
                                                              // such as archive bulk-load.
    cf_opts.set_max_write_buffer_number(4);
    // Larger SST files = fewer files at every level = less metadata,
    // smaller index/bloom overhead, fewer files for compaction to track.
    // Default is 64MB; bump to 128MB.
    cf_opts.set_target_file_size_base(TARGET_FILE_SIZE_BASE);
    cf_opts.set_disable_auto_compactions(disable_auto_compactions);
    if *OPTIMIZE_FILTERS_FOR_HITS {
        cf_opts.set_optimize_filters_for_hits(true);
    }
    // Disable TTL-based compaction. Archive data is immutable — recompacting
    // old SST files just because they exceed 30 days (the default set by
    // optimize_level_style_compaction) provides no benefit and causes massive
    // temporary disk usage spikes (e.g. ~30 GB for AddressToStorage L6 rewrites).
    cf_opts.set_ttl(0);

    if bulk_load {
        // Disable every back-pressure mechanism on the writer thread. Auto
        // compaction still runs in the background to drain L0 → L1
        // incrementally, but if it can't keep up the writer must NOT be
        // throttled — archive ingest treats the source as replayable and
        // would rather pay the disk cost than slow down.
        // (Defaults: slowdown 20 files, stop 24 files, soft 64GB, hard 256GB.)
        cf_opts.set_level_zero_slowdown_writes_trigger(i32::MAX);
        cf_opts.set_level_zero_stop_writes_trigger(i32::MAX);
        cf_opts.set_soft_pending_compaction_bytes_limit(0);
        cf_opts.set_hard_pending_compaction_bytes_limit(0);
        // Push the L0 → L1 compaction trigger from the default 4 files up to
        // 50 so background compaction stops competing with the WAL writer
        // for disk bandwidth on slower NVMes. Observed on a ~150 MB/s NVMe:
        // ingest at 1024-block checkpoints had compaction reading ~40 MB/s
        // and writing ~30 MB/s while the WAL writer needed ~250 MB/checkpoint
        // → checkpoint stalls 14s. Letting L0 grow to 50 files frees disk
        // bandwidth for the WAL/flush path; the deferred compaction work is
        // picked up by the final manual compact() the caller runs at end of
        // ingest.
        cf_opts.set_level_zero_file_num_compaction_trigger(50);
    }

    // Compression policy.
    //
    // Two policies coexist, gated by `archive_zstd_compression`:
    //
    // * `archive_zstd_compression = false` (default — preserves pre-branch
    //   behavior for existing deployments):
    //   - Lz4: L0/L1 = None in normal mode, LZ4 in bulk-load; L2-L6 = LZ4.
    //   - Zstd: L0 = None in normal mode, LZ4 in bulk-load; L1 = LZ4; L2-L6 = ZSTD-with-dict.
    //
    // * `archive_zstd_compression = true` (opt-in — newer policy from this branch):
    //   - Lz4: LZ4 across all levels unconditionally.
    //   - Zstd: L0-L1 = LZ4 unconditionally; L2-L6 = ZSTD-with-dict.
    //   The unconditional shallow-level compression fixes a bug where a
    //   bulk-loaded DB reopened in normal mode would have its L0 SSTs
    //   (written as LZ4) rewritten as None on cascade, inflating disk by
    //   ~1.7× until the data reached the next compressed level. LZ4
    //   decompresses at ~4 GB/s — comparable to NVMe sequential read — so
    //   shallow compression has negligible read-latency cost.
    //
    // NOTE on dynamic levels: this CF enables level_compaction_dynamic_level_bytes,
    // so physical level numbers below the flush level shift with DB size. What
    // matters is that the flush output (compression_per_level[0]) and all deeper
    // levels reachable via cascade are set consistently — they are.
    //
    // NOTE on overrides: optimize_level_style_compaction() populates compression_per_level
    // (L0-L1: None, L2+: LZ4), which takes precedence over set_compression_type().
    // We must use set_compression_per_level() to override it reliably.
    match compression {
        CfCompression::None => {
            cf_opts.set_compression_per_level(&[
                rocksdb::DBCompressionType::None,
                rocksdb::DBCompressionType::None,
                rocksdb::DBCompressionType::None,
                rocksdb::DBCompressionType::None,
                rocksdb::DBCompressionType::None,
                rocksdb::DBCompressionType::None,
                rocksdb::DBCompressionType::None,
            ]);
        }
        CfCompression::Lz4 => {
            let l0_l1 = if archive_zstd_compression || bulk_load {
                rocksdb::DBCompressionType::Lz4
            } else {
                rocksdb::DBCompressionType::None
            };
            cf_opts.set_compression_per_level(&[
                l0_l1,
                l0_l1,
                rocksdb::DBCompressionType::Lz4,
                rocksdb::DBCompressionType::Lz4,
                rocksdb::DBCompressionType::Lz4,
                rocksdb::DBCompressionType::Lz4,
                rocksdb::DBCompressionType::Lz4,
            ]);
        }
        CfCompression::Zstd => {
            let l0 = if archive_zstd_compression || bulk_load {
                rocksdb::DBCompressionType::Lz4
            } else {
                rocksdb::DBCompressionType::None
            };
            cf_opts.set_compression_per_level(&[
                l0,
                rocksdb::DBCompressionType::Lz4,
                rocksdb::DBCompressionType::Zstd,
                rocksdb::DBCompressionType::Zstd,
                rocksdb::DBCompressionType::Zstd,
                rocksdb::DBCompressionType::Zstd,
                rocksdb::DBCompressionType::Zstd,
            ]);
            cf_opts.set_zstd_max_train_bytes(1024 * 1024);
            cf_opts.set_compression_options(-14, 3, 0, 16 * 1024);
            // A table built with a dictionary buffers its data blocks to
            // sample them, up to the smaller of its target file size and
            // `max_dict_buffer_bytes` (0: no limit). An SstFileWriter has no
            // target file size, so without this limit it holds the whole
            // file in memory and reports a size of 0 until it finishes, and
            // `SstSink` never rolls it: on `archive-udt convert` each worker
            // held its whole shard (36 GB within two minutes on OP). The
            // target file size keeps compactions as they were.
            // SAFETY: `cf_opts` owns the options pointer for the call.
            unsafe {
                librocksdb_sys::rocksdb_options_set_compression_options_max_dict_buffer_bytes(
                    cf_opts.as_raw_ptr(),
                    TARGET_FILE_SIZE_BASE,
                );
            }
        }
    }

    cf_opts
}

/// Target SST size of the archive CFs, and the cap on the data a table built
/// with a ZSTD dictionary buffers before training it.
const TARGET_FILE_SIZE_BASE: u64 = 128 << 20;

#[inline]
fn rocksdb_options(disable_auto_compactions: bool) -> Options {
    let mut opts = Options::default();
    opts.create_missing_column_families(true);
    opts.create_if_missing(true);
    opts.set_use_fsync(false);
    opts.set_keep_log_file_num(1);
    // Larger sync chunks: amortise the per-fsync cost during heavy writes
    // (archive bulk-load and background compaction) at the small cost of a
    // slightly larger window of dirty pages on crash.
    opts.set_bytes_per_sync(4 << 20); // 4MB
    opts.set_write_buffer_size(1 << 28); // e.g., 256MB
    opts.set_max_bytes_for_level_base(1 << 28); // e.g., 256MB
    opts.set_max_total_wal_size(1 << 29); // e.g., 512MB
                                          // Background concurrency. The previous value (2) covered flush + a single
                                          // compaction job, which serialised L0 → L1 across CFs and bottlenecked
                                          // archive bulk-load; standalone reads/writes also benefit from faster
                                          // background compaction. `max_subcompactions` lets a single big
                                          // compaction (e.g. AddressToStorage) split into parallel ranges.
    opts.increase_parallelism(8);
    opts.set_max_subcompactions(4);
    opts.set_use_direct_io_for_flush_and_compaction(true);
    opts.set_disable_auto_compactions(disable_auto_compactions);

    if let Ok(max_open_file_string) = env::var("ROCKSDB_MAX_OPEN_FILE") {
        if let Ok(max_open_file) = max_open_file_string.parse::<i32>() {
            opts.set_max_open_files(max_open_file);
            info!(
                target = "rocksdb",
                "set rocksdb max open file to {}", max_open_file
            );
        }
    }

    if let Ok(set_direct_io) = env::var("ROCKSDB_DIRECT_IO") {
        if set_direct_io == "1" || set_direct_io == "true" || set_direct_io == "TRUE" {
            opts.set_use_direct_reads(true);
            info!(target = "rocksdb", "set rocksdb use direct reads");
        }
    }
    // Disabling dumping stats to files because the stats are exported to
    // Prometheus.
    opts.set_stats_persist_period_sec(0);
    opts.set_stats_dump_period_sec(0);

    opts
}

/// The column families of an archive without `BlockNumToBlockInfo`, in
/// creation order. With it, `BlockHashToBlockInfo` is dropped once replaced.
const ARCHIVE_COLUMNS: [StorageTypeColumn; 6] = [
    StorageTypeColumn::LatestBlockHash,
    StorageTypeColumn::BlockHashToBlockInfo,
    StorageTypeColumn::BlockNumToBlockHash,
    StorageTypeColumn::AddressToAccount,
    StorageTypeColumn::AddressToStorage,
    StorageTypeColumn::HashToCode,
];

/// The archive column families of the database at `path`, or `None` if
/// there is no database.
fn existing_columns(path: &Path) -> Option<Vec<StorageTypeColumn>> {
    let names = DB::list_cf(&Options::default(), path).ok()?;
    Some(
        ARCHIVE_COLUMNS
            .into_iter()
            .chain([
                StorageTypeColumn::BlockNumToBlockInfo,
                StorageTypeColumn::ArchiveV4Log,
            ])
            .filter(|col| names.iter().any(|name| name == col.to_str()))
            .collect(),
    )
}

/// The standard options of one archive column family. `udt` selects schema
/// v3 for the versioned CFs (`AddressToAccount`, `AddressToStorage`): keys
/// without the version tail, the block as a u64 user-defined timestamp, and
/// whole-key filters instead of the prefix bloom.
fn archive_cf_options(
    col: StorageTypeColumn,
    shared_cache: &Cache,
    disable_auto_compactions: bool,
    bulk_load: bool,
    archive_zstd_compression: bool,
    udt: bool,
) -> Options {
    // The three large CFs (BlockHashToBlockInfo, AddressToAccount,
    // AddressToStorage) use Lz4 by default. Opt into Zstd-with-dict at deep
    // levels via `archive_zstd_compression` for ~15-20% extra ratio at the cost
    // of ~2× compaction CPU and ~3× cold-read decode latency. HashToCode is
    // always Zstd: code blobs benefit from dict compression regardless.
    // v3 archives always use Zstd: on bsc it cut the database by 17% and disk
    // reads per request by 6%, for 2% more CPU with digested dictionaries.
    let archive_zstd_compression = archive_zstd_compression || udt;
    let big_cf_compression = if archive_zstd_compression {
        CfCompression::Zstd
    } else {
        CfCompression::Lz4
    };
    let (prefix, compression, udt) = match col {
        // Single record / 32-byte values: no compression needed.
        StorageTypeColumn::LatestBlockHash | StorageTypeColumn::BlockNumToBlockHash => {
            (0, CfCompression::None, false)
        }
        StorageTypeColumn::BlockHashToBlockInfo => (0, big_cf_compression, false),
        StorageTypeColumn::AddressToAccount => (if udt { 0 } else { 32 }, big_cf_compression, udt),
        StorageTypeColumn::AddressToStorage => (if udt { 0 } else { 64 }, big_cf_compression, udt),
        // Large code blobs (KB~tens of KB): ZSTD for high compression.
        StorageTypeColumn::HashToCode => (0, CfCompression::Zstd, false),
        StorageTypeColumn::BlockNumToBlockInfo => (0, CfCompression::Zstd, false),
        // Only opened to be dropped.
        StorageTypeColumn::ArchiveV4Log => (0, CfCompression::Lz4, false),
    };
    // Block infos are read for ranges of consecutive numbers: larger blocks
    // put more of a range in one read.
    let block_size = if col == StorageTypeColumn::BlockNumToBlockInfo {
        16 * 1024
    } else {
        4 * 1024
    };
    let mut opts = rocksdb_column_options(
        shared_cache,
        block_size,
        prefix,
        disable_auto_compactions,
        compression,
        bulk_load,
        archive_zstd_compression,
        udt,
    );
    if col == StorageTypeColumn::BlockNumToBlockInfo {
        // Its one-time copy ingests many overlapping files at once. A write
        // stall here would stop every write of the database.
        opts.set_level_zero_slowdown_writes_trigger(i32::MAX);
        opts.set_level_zero_stop_writes_trigger(i32::MAX);
        opts.set_soft_pending_compaction_bytes_limit(0);
        opts.set_hard_pending_compaction_bytes_limit(0);
    }
    opts
}

/// Build the descriptors of the archive column families `cols` with the
/// standard archive options. Shared by [`DataBaseRef::open_inner`] and the
/// offline re-encode path so a re-encoded DB is option-compatible with a
/// normally-opened one.
fn archive_cf_descriptors(
    shared_cache: &Cache,
    disable_auto_compactions: bool,
    bulk_load: bool,
    archive_zstd_compression: bool,
    udt: bool,
    cols: &[StorageTypeColumn],
) -> Vec<ColumnFamilyDescriptor> {
    cols.iter()
        .map(|&col| {
            ColumnFamilyDescriptor::new(
                col.to_str(),
                archive_cf_options(
                    col,
                    shared_cache,
                    disable_auto_compactions,
                    bulk_load,
                    archive_zstd_compression,
                    udt,
                ),
            )
        })
        .collect()
}

/// Split the leading-byte keyspace `0..=255` into `jobs` contiguous shards,
/// each `(lo, hi)` covering first-byte `[lo, hi)` (`hi = None` = to the end).
/// Account/storage keys begin with a uniformly-distributed 32-byte hash, so
/// equal byte ranges give roughly balanced shards.
fn shard_bounds(jobs: usize) -> Vec<(u8, Option<u8>)> {
    let jobs = jobs.clamp(1, 256);
    (0..jobs)
        .map(|i| {
            let lo = (i * 256 / jobs) as u8;
            let hi_idx = (i + 1) * 256 / jobs;
            let hi = if hi_idx >= 256 {
                None
            } else {
                Some(hi_idx as u8)
            };
            (lo, hi)
        })
        .collect()
}

/// Re-encode one versioned CF (`AddressToAccount`/`AddressToStorage`) from
/// legacy into inverted SST files using `jobs` parallel workers sharded by the
/// leading key byte, then ingest them. Each worker scans its disjoint key
/// range, buffers one prefix at a time and emits it sorted (the tail rewrite
/// reverses order within a prefix), and drops orphaned `u64::MAX` sentinels.
/// A nonzero `buffer_limit` splits large prefixes into bounded sorted SST runs.
/// Returns `(kept, dropped)`.
#[allow(clippy::too_many_arguments)]
fn reencode_versioned_cf(
    src: &DB,
    dst: &DB,
    col: StorageTypeColumn,
    prefix_len: usize,
    jobs: usize,
    buffer_limit: usize,
    sst_opts: &Options,
    tmp_dir: &Path,
    roll_bytes: u64,
) -> Result<(u64, u64), Error> {
    let bounds = shard_bounds(jobs);
    let n = bounds.len();
    let processed = AtomicU64::new(0);
    let kept = AtomicU64::new(0);
    let dropped = AtomicU64::new(0);
    let progress_bps: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(0)).collect();
    let stop = AtomicBool::new(false);
    let start = std::time::Instant::now();
    let name = col.to_str();
    let label = col.to_display();

    let paths = std::thread::scope(|scope| -> Result<Vec<std::path::PathBuf>, Error> {
        // Progress monitor: keyspace position (leading byte), robust to the
        // obsolete-entry inflation that makes key counts useless here.
        scope.spawn(|| {
            let mut ticks = 0u64;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                ticks += 1;
                if ticks % 5 != 0 {
                    continue; // log every ~5s, but check `stop` every 1s
                }
                let covered: f64 = bounds
                    .iter()
                    .zip(&progress_bps)
                    .map(|((lo, hi), bps)| {
                        let width = (hi.map(u32::from).unwrap_or(256) - *lo as u32) as f64;
                        width * (bps.load(Ordering::Relaxed) as f64 / 10_000.0)
                    })
                    .sum();
                let frac = (covered / 256.0).clamp(0.0, 1.0);
                let elapsed = start.elapsed().as_secs_f64();
                let eta = if frac > 0.0001 {
                    elapsed * (1.0 - frac) / frac
                } else {
                    0.0
                };
                info!(target: "migrate",
                    "reencode {} progress: {:.2}% of keyspace, {} records, elapsed={} eta~{}",
                    label, frac * 100.0, processed.load(Ordering::Relaxed),
                    fmt_hms(elapsed), fmt_hms(eta));
            }
        });

        let mut handles = Vec::with_capacity(n);
        for (i, (lo, hi)) in bounds.iter().copied().enumerate() {
            let processed = &processed;
            let kept = &kept;
            let dropped = &dropped;
            let progress_bps = &progress_bps;
            handles.push(
                scope.spawn(move || -> Result<Vec<std::path::PathBuf>, Error> {
                    let cf = src.cf_handle(name).unwrap();
                    let mut ro = ReadOptions::default();
                    ro.set_verify_checksums(false);
                    ro.set_total_order_seek(true);
                    ro.set_readahead_size(16 * 1024 * 1024);
                    ro.set_iterate_lower_bound(vec![lo]);
                    if let Some(h) = hi {
                        ro.set_iterate_upper_bound(vec![h]);
                    }
                    // Shard position is taken from the leading 4 key bytes
                    // (uniform hash) for smooth sub-byte progress; a single byte
                    // is too coarse (billions of keys share one leading byte).
                    let lo_w = (lo as u64) << 24;
                    let hi_w = hi.map(|h| (h as u64) << 24).unwrap_or(1u64 << 32);
                    let range_w = (hi_w - lo_w).max(1);
                    let mut sink = SstSink::new(
                        sst_opts,
                        tmp_dir.to_path_buf(),
                        format!("{name}_{i}"),
                        roll_bytes,
                    );
                    let mut buf: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                    let mut buffered_bytes = 0usize;
                    let mut cur_prefix: Option<Vec<u8>> = None;
                    let mut local_kept = 0u64;
                    let mut local_dropped = 0u64;
                    let mut since_report = 0u64;

                    fn flush_prefix(
                        buf: &mut Vec<(Vec<u8>, Vec<u8>)>,
                        sink: &mut SstSink,
                    ) -> Result<u64, Error> {
                        buf.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                        for (k, v) in buf.iter() {
                            sink.put(k, v)?;
                        }
                        let c = buf.len() as u64;
                        buf.clear();
                        Ok(c)
                    }

                    for item in src.iterator_cf_opt(cf, ro, IteratorMode::Start) {
                        let (key, value) = item.map_err(Error::RocksDB)?;
                        let klen = key.len();
                        let block = u64::from_be_bytes(key[klen - 8..].try_into().unwrap());
                        since_report += 1;
                        if since_report >= 50_000 {
                            processed.fetch_add(since_report, Ordering::Relaxed);
                            since_report = 0;
                            let key_w = u32::from_be_bytes(key[0..4].try_into().unwrap()) as u64;
                            let pos = key_w.saturating_sub(lo_w) as f64 / range_w as f64;
                            progress_bps[i]
                                .store((pos.clamp(0.0, 1.0) * 10_000.0) as u32, Ordering::Relaxed);
                        }
                        if block == u64::MAX {
                            local_dropped += 1; // orphaned pre-#104 dual-write sentinel
                            continue;
                        }
                        if cur_prefix.as_deref() != Some(&key[..prefix_len]) {
                            if !buf.is_empty() {
                                local_kept += flush_prefix(&mut buf, &mut sink)?;
                                buffered_bytes = 0;
                            }
                            cur_prefix = Some(key[..prefix_len].to_vec());
                        }
                        let mut new_key = key.to_vec();
                        new_key[klen - 8..].copy_from_slice(&(u64::MAX - block).to_be_bytes());
                        buffered_bytes +=
                            new_key.len() + value.len() + size_of::<(Vec<u8>, Vec<u8>)>();
                        buf.push((new_key, value.to_vec()));
                        if buffer_limit != 0 && buffered_bytes >= buffer_limit {
                            local_kept += flush_prefix(&mut buf, &mut sink)?;
                            // The next chunk sorts before this one after inversion.
                            sink.finish_file()?;
                            buffered_bytes = 0;
                        }
                    }
                    if !buf.is_empty() {
                        local_kept += flush_prefix(&mut buf, &mut sink)?;
                    }
                    processed.fetch_add(since_report, Ordering::Relaxed);
                    kept.fetch_add(local_kept, Ordering::Relaxed);
                    dropped.fetch_add(local_dropped, Ordering::Relaxed);
                    progress_bps[i].store(10_000, Ordering::Relaxed);
                    sink.finish()
                }),
            );
        }

        let mut paths = Vec::new();
        for h in handles {
            match h.join() {
                Ok(r) => paths.extend(r?),
                Err(_) => {
                    stop.store(true, Ordering::Relaxed);
                    return Err(Error::UnSupported(format!(
                        "reencode worker for {name} panicked"
                    )));
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
        Ok(paths)
    })?;

    if !paths.is_empty() {
        let cf = dst.cf_handle(name).unwrap();
        dst.ingest_external_file_cf_opts(cf, &ingest_external_file_options(), paths)
            .map_err(Error::RocksDB)?;
    }
    Ok((
        kept.load(Ordering::Relaxed),
        dropped.load(Ordering::Relaxed),
    ))
}

/// Decode a stored block info: the RLP header, then the JSON `OtherFields`
/// if any.
fn decode_block_info(hash: H256, mut buf: &[u8]) -> Result<BlockInfo, Error> {
    let header = decode_archive_header(&mut buf)?;
    let other = if buf.is_empty() {
        Default::default()
    } else {
        serde_json::from_slice(buf).unwrap_or_default()
    };
    Ok(BlockInfo {
        inner: Block {
            header: Header {
                hash,
                inner: header,
                ..Default::default()
            },
            ..Default::default()
        },
        other,
    })
}

pub(crate) fn decode_archive_header(buf: &mut &[u8]) -> Result<RawHeader, Error> {
    let original = *buf;
    Ok(match RawHeader::decode(buf) {
        Ok(header) => header,
        Err(_) => {
            *buf = original;
            let rlp_head = alloy_rlp::Header::decode(buf)?;
            if !rlp_head.list {
                Err(alloy_rlp::Error::NonCanonicalSingleByte)?;
            }
            if buf.len() < rlp_head.payload_length {
                Err(alloy_rlp::Error::InputTooShort)?;
            }
            let (payload, remaining) = buf.split_at(rlp_head.payload_length);
            *buf = remaining;
            let buf = &mut &payload[..];

            // Some chains omit withdrawalsRoot while retaining later optional
            // fields. Distinguish 32-byte hashes from u64 RLP integers, and
            // keep the trailing JSON outside the header payload. Unknown tail
            // fields remain tolerated by the archive/rewind reader.
            fn hash(buf: &mut &[u8]) -> Option<H256> {
                (buf.first() == Some(&0xa0)).then(|| H256::decode(buf).ok())?
            }
            fn int(buf: &mut &[u8]) -> Option<u64> {
                buf.first().filter(|byte| **byte <= 0x88)?;
                u64::decode(buf).ok()
            }
            RawHeader {
                parent_hash: Decodable::decode(buf)?,
                ommers_hash: Decodable::decode(buf)?,
                beneficiary: Decodable::decode(buf)?,
                state_root: Decodable::decode(buf)?,
                transactions_root: Decodable::decode(buf)?,
                receipts_root: Decodable::decode(buf)?,
                logs_bloom: Decodable::decode(buf)?,
                difficulty: Decodable::decode(buf)?,
                number: u64::decode(buf)?,
                gas_limit: u64::decode(buf)?,
                gas_used: u64::decode(buf)?,
                timestamp: Decodable::decode(buf)?,
                extra_data: Decodable::decode(buf)?,
                mix_hash: Decodable::decode(buf)?,
                nonce: B64::decode(buf)?,
                base_fee_per_gas: int(buf),
                withdrawals_root: hash(buf),
                blob_gas_used: int(buf),
                excess_blob_gas: int(buf),
                parent_beacon_block_root: hash(buf),
                requests_hash: hash(buf),
                block_access_list_hash: hash(buf),
                slot_number: int(buf),
            }
        }
    })
}

impl DataBaseRef {
    /// Open the archive RocksDB with default throttles. Set
    /// `disable_auto_compactions=true` if a caller plans to run its own
    /// manual `compact()` and doesn't want background work in between.
    ///
    /// For archive-init bulk ingest, prefer [`Self::open_for_bulk_load`]
    /// which disables the L0 / pending-compaction throttles so the writer
    /// is never back-pressured by lagging compaction.
    pub fn open<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        disable_auto_compactions: bool,
        archive_zstd_compression: bool,
    ) -> Self {
        Self::try_open(
            path,
            cache_size,
            disable_auto_compactions,
            archive_zstd_compression,
        )
        .expect("Failed to open archive RocksDB")
    }

    /// [`Self::open`], returning the error of an archive that cannot be opened.
    pub fn try_open<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        disable_auto_compactions: bool,
        archive_zstd_compression: bool,
    ) -> Result<Self, Error> {
        Self::open_inner(
            path,
            cache_size,
            disable_auto_compactions,
            false,
            archive_zstd_compression,
            false,
        )
    }

    /// Open the archive RocksDB tuned for bulk ingest:
    /// - Auto-compactions ON: RocksDB drains L0 → L1 in the background as
    ///   files accumulate, so disk doesn't grow unbounded during long
    ///   ingests.
    /// - L0 slowdown/stop triggers and pending-compaction byte limits
    ///   disabled: background compaction never back-pressures the writer.
    /// - WAL is on (same as `open()`); callers wanting durable resume
    ///   should mark each checkpoint batch as `set_sync(true)` so the WAL
    ///   is fsynced before the commit returns.
    pub fn open_for_bulk_load<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        archive_zstd_compression: bool,
    ) -> Self {
        warn!(
            target = "rocksdb",
            "Opening RocksDB archive in BULK-LOAD mode: \
             L0/pending-compaction throttles disabled (auto compactions still on, \
             WAL still on). Caller is expected to drive durability by calling \
             commit() with sync=true on checkpoint batches."
        );
        // Note: disable_auto_compactions = false. Earlier revisions disabled
        // auto compactions and tried to do periodic manual compactions, but
        // every `compact_range_cf(.., None, None)` is a full-range manual
        // compaction (work proportional to total written so far), so periodic
        // calls produced O(N²) total compaction work. Letting RocksDB do
        // incremental L0 → L1 in the background keeps each step bounded.
        Self::open_inner(
            path,
            cache_size,
            false,
            true,
            archive_zstd_compression,
            false,
        )
        .expect("Failed to open archive RocksDB for bulk load")
    }

    pub(crate) fn open_for_rewind(path: &Path, cache_size: usize) -> Result<Self, Error> {
        Self::open_offline(path, cache_size)
    }

    /// Open for an offline tool: no background work (on schema v4: no
    /// flush, merge, base rewrite or page-cache snapshot), as `rewind` and
    /// `db-migrate` need.
    pub(crate) fn open_offline(path: &Path, cache_size: usize) -> Result<Self, Error> {
        Self::open_inner(path, cache_size, false, false, false, true)
    }

    /// Open a schema v4 archive: the files of its store, and the index from
    /// block hash to number built over them. `cache_size` (MiB) is the
    /// store's whole budget. There is no RocksDB.
    fn open_v4(
        path: &Path,
        cache_size: usize,
        bulk_load: bool,
        maintenance: bool,
    ) -> Result<Self, Error> {
        let store_dir = path.join(v4::STORE_DIR);
        if path.join("CURRENT").exists() {
            // Development builds kept block infos and code in a RocksDB
            // next to the store; no released one did.
            return Err(Error::UnSupported(format!(
                "{} is a schema v4 archive with a RocksDB, as a development build laid it \
                 out: convert its v3 source again",
                path.display()
            )));
        }
        let serving = !bulk_load && !maintenance;
        let budget = (cache_size as u64) << 20;
        let mut options = if maintenance {
            v4::Options::maintenance(budget)
        } else if bulk_load {
            v4::Options::bulk_load(budget)
        } else {
            v4::Options::serving(budget)
        };
        if serving {
            options.page_cache_snapshot_path = Some(path.join(v4::HOT_PAGES_FILE));
        }
        let store = v4::Store::open(&store_dir, options)?;
        // Requests name blocks by hash; the files hold them by number.
        let block_index = Arc::new(BlockIndex::open(&store, path)?);
        let db_ref = Self {
            db: Rocks(None),
            code_cache: build_code_cache(),
            block_info_cache: build_block_info_cache(),
            block_index: Some(block_index),
            state_cache: if serving {
                StateCache::from_env()
            } else {
                None
            },
            udt: false,
            v4: Some(store),
        };
        // The write path encodes keys as schema v2 does.
        set_inverted_block_encoding(true);
        if let Some(cache) = &db_ref.state_cache {
            cache.advance_head(db_ref.read_latest_block_num()?.unwrap_or(0));
        }
        Ok(db_ref)
    }

    fn open_inner<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        disable_auto_compactions: bool,
        bulk_load: bool,
        archive_zstd_compression: bool,
        maintenance: bool,
    ) -> Result<Self, Error> {
        let path = path.as_ref();
        let schema = udt::schema_file(path)?;
        if schema == Some(4) {
            return Self::open_v4(path, cache_size, bulk_load, maintenance);
        }
        let udt = schema == Some(3);
        let total_cache_size = cache_size;
        // Estimated entry charge 0: the table grows with the entries. A fixed
        // estimate sizes the table for that many entries; the cache holds ~4KB
        // blocks, so an 8KB estimate ran out of slots before using its bytes.
        let shared_cache = Cache::new_hyper_clock_cache(1024 * 1024 * total_cache_size, 0);
        info!(
            target = "rocksdb",
            "Created shared Clock Cache with size: {}MB for archive (bulk_load={}, archive_zstd_compression={})",
            total_cache_size,
            bulk_load,
            archive_zstd_compression,
        );

        let serving = !bulk_load && !maintenance;
        let by_number = !maintenance && block_index::enabled();
        let existing = existing_columns(path);
        let has = |col| existing.as_ref().is_some_and(|cols| cols.contains(&col));
        // Block infos are by hash (CF 2) or by number (CF 7); both are open
        // only while they move to CF 7.
        let mut headers_cf = has(StorageTypeColumn::BlockHashToBlockInfo)
            || !(by_number || has(StorageTypeColumn::BlockNumToBlockInfo));
        let mut index_cf = by_number || has(StorageTypeColumn::BlockNumToBlockInfo);
        let mut cols: Vec<StorageTypeColumn> = ARCHIVE_COLUMNS
            .into_iter()
            .filter(|&col| col != StorageTypeColumn::BlockHashToBlockInfo || headers_cf)
            .collect();
        if index_cf {
            cols.push(StorageTypeColumn::BlockNumToBlockInfo);
        }
        let cfs = archive_cf_descriptors(
            &shared_cache,
            disable_auto_compactions,
            bulk_load,
            archive_zstd_compression,
            udt,
            &cols,
        );
        let mut db_opt = rocksdb_options(disable_auto_compactions);
        if maintenance {
            db_opt.create_if_missing(false);
            db_opt.create_missing_column_families(false);
        }
        if serving {
            stats::enable(&mut db_opt);
        }
        let mut db = DB::open_cf_descriptors(&db_opt, path, cfs)?;
        let mut block_index = None;
        if headers_cf && index_cf {
            let info_cf = StorageTypeColumn::BlockNumToBlockInfo;
            if has(info_cf) {
                // Left by an interrupted move.
                db.drop_cf(info_cf.to_str())?;
            }
            if by_number {
                if has(info_cf) {
                    db.create_cf(
                        info_cf.to_str(),
                        &archive_cf_options(
                            info_cf,
                            &shared_cache,
                            disable_auto_compactions,
                            bulk_load,
                            archive_zstd_compression,
                            udt,
                        ),
                    )?;
                }
                warn!(target: "rocksdb", "moving block infos to BlockNumToBlockInfo");
                let index = BlockIndex::rebuild(&db, path)?;
                block_index::copy_block_infos(&db, &db, &path.join(".block_index_tmp"), &index)?;
                warn!(target: "rocksdb", "moving block infos: dropping BlockHashToBlockInfo");
                db.drop_cf(StorageTypeColumn::BlockHashToBlockInfo.to_str())?;
                headers_cf = false;
                block_index = Some(Arc::new(index));
            } else {
                index_cf = false;
            }
        } else if index_cf {
            block_index = Some(Arc::new(BlockIndex::open(&db, path)?));
        }
        cols.retain(|&col| match col {
            StorageTypeColumn::BlockHashToBlockInfo => headers_cf,
            StorageTypeColumn::BlockNumToBlockInfo => index_cf,
            _ => true,
        });
        if serving {
            stats::spawn_exporter(db_opt, shared_cache.clone(), 1024 * 1024 * total_cache_size);
        }
        let cols = cols
            .into_iter()
            .map(|col| {
                let cf = db.cf_handle(col.to_str()).unwrap();
                (col, NonNull::new(cf as *const _ as *mut _).unwrap())
            })
            .collect();
        let inner = Arc::new(DataBaseInner { _cols: cols, db });
        let db_ref = Self {
            db: Rocks(Some(inner)),
            code_cache: build_code_cache(),
            block_info_cache: build_block_info_cache(),
            block_index,
            state_cache: if serving {
                StateCache::from_env()
            } else {
                None
            },
            udt,
            v4: None,
        };
        // Self-describing encoding: if the DB records its block-height key
        // encoding, honor it (a legacy DB has no marker and is left untouched),
        // so the node can't mistake an inverted DB for a legacy one.
        if !maintenance {
            db_ref.align_encoding_from_marker();
        }
        if let Some(cache) = &db_ref.state_cache {
            cache.advance_head(db_ref.read_latest_block_num()?.unwrap_or(0));
        }
        Ok(db_ref)
    }
}

impl DataBaseRef {
    /// Read the stored block-height encoding marker: `Some(true)` = inverted,
    /// `Some(false)` = legacy, `None` = unmarked (legacy / pre-marker).
    pub fn read_encoding_marker(&self) -> Result<Option<bool>, Error> {
        // Schema v4 takes its writes in the inverted encoding only.
        if self.v4.is_some() {
            return Ok(Some(true));
        }
        let cf = self
            .db
            .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
            .unwrap();
        Ok(self
            .db
            .get_cf_opt(cf, ENCODING_MARKER_KEY, &rocksdb_read_options())?
            .and_then(|v| v.first().copied())
            .map(|b| b == 1))
    }

    /// Record this DB's block-height encoding so future opens are self-describing.
    pub fn write_encoding_marker(&self, inverted: bool) -> Result<(), Error> {
        if self.v4.is_some() {
            return if inverted {
                Ok(())
            } else {
                Err(Error::UnSupported(
                    "a schema v4 archive needs --inverted-block-encoding".into(),
                ))
            };
        }
        let cf = self
            .db
            .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
            .unwrap();
        self.db.put_cf(cf, ENCODING_MARKER_KEY, [inverted as u8])?;
        Ok(())
    }

    /// If the DB carries an encoding marker, align the process-wide
    /// `inverted_block_encoding` flag to it (warning if the configured flag
    /// disagreed). The DB is the source of truth; the CLI flag is only a
    /// fallback for unmarked legacy DBs.
    fn align_encoding_from_marker(&self) {
        match self.read_encoding_marker() {
            Ok(Some(inv)) => {
                if inv != inverted_block_encoding() {
                    warn!(
                        target: "rocksdb",
                        "archive DB encoding marker = inverted:{}, but configured \
                         --inverted-block-encoding = {}; trusting the DB marker",
                        inv,
                        inverted_block_encoding()
                    );
                }
                set_inverted_block_encoding(inv);
            }
            Ok(None) => {} // unmarked legacy DB: keep the configured flag
            Err(e) => warn!(target: "rocksdb", "failed to read encoding marker: {e}"),
        }
    }

    /// Offline rebuild of a **legacy (ascending)** archive RocksDB into the
    /// **inverted (descending)** block-height key encoding, without re-syncing
    /// from S3.
    ///
    /// Pure byte-level transform: only the `AddressToAccount` /
    /// `AddressToStorage` version tails are rewritten (`block_num` ->
    /// `u64::MAX - block_num`); every other CF is copied verbatim. Orphaned
    /// pre-#104 dual-write `u64::MAX` latest-pointer rows are dropped — the
    /// inverted reader (forward `seek` to the real head) never uses them, and
    /// keeping them would shadow the real newest version.
    ///
    /// Uses raw `rocksdb::DB` handles directly, so
    /// source and destination can be open at once; the source is opened
    /// read-only and is never modified. The destination is created fresh with
    /// the standard archive CF options, so it is option-compatible with a
    /// normally-opened archive DB. The destination must not already exist /
    /// contain these CFs.
    pub fn reencode_legacy_to_inverted<P: AsRef<Path>>(
        src_path: P,
        dst_path: P,
        cache_size: usize,
        jobs: usize,
        buffer_mb: usize,
    ) -> Result<(), Error> {
        let buffer_limit = buffer_mb.saturating_mul(1024 * 1024);
        // 0 = auto: one worker per core, capped (more than ~16 rarely helps and
        // just multiplies the per-shard read/SST overhead).
        let jobs = if jobs == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(1, 16)
        } else {
            jobs.clamp(1, 16)
        };
        info!(target: "migrate", "reencode: legacy -> inverted with {jobs} worker(s), \
            buffer threshold={buffer_mb} MiB/worker (0=unlimited)");

        // Source: read-only, bounded fds (archive DBs have very many SSTs, so
        // the default unlimited max_open_files trips the OS fd limit).
        let mut src_opts = Options::default();
        src_opts.set_max_open_files(
            env::var("ROCKSDB_MAX_OPEN_FILE")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(512),
        );
        // The destination keeps the source's block infos, by hash or by
        // number.
        let cols = existing_columns(src_path.as_ref()).unwrap_or_default();
        let cf_names = cols.iter().map(|col| col.to_str());
        let src = DB::open_cf_for_read_only(&src_opts, &src_path, cf_names, false)
            .map_err(Error::RocksDB)?;

        // Guard: refuse to re-encode a source that is already inverted.
        {
            let src_cf1 = src
                .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
                .unwrap();
            let marker = src
                .get_cf(src_cf1, ENCODING_MARKER_KEY)
                .map_err(Error::RocksDB)?
                .and_then(|v| v.first().copied());
            if marker == Some(1) {
                return Err(Error::UnSupported(
                    "source archive is already inverted (encoding marker = inverted); \
                     nothing to re-encode"
                        .to_string(),
                ));
            }
        }

        // Destination: fresh DB with the standard archive CF options.
        let shared_cache = Cache::new_hyper_clock_cache(1024 * 1024 * cache_size, 8192);
        let dst_cfs = archive_cf_descriptors(&shared_cache, false, false, false, false, &cols);
        let dst = DB::open_cf_descriptors(&rocksdb_options(false), &dst_path, dst_cfs)
            .map_err(Error::RocksDB)?;

        // Full-scan read options: total_order_seek so the prefix-extractor CFs
        // are traversed completely (a migration must not drop any key), plus a
        // large readahead so the sequential scan stays disk-sequential.
        let scan_ro = || {
            let mut r = ReadOptions::default();
            r.set_verify_checksums(false);
            r.set_total_order_seek(true);
            r.set_readahead_size(16 * 1024 * 1024);
            r
        };

        let start = std::time::Instant::now();

        // SST staging dir on the SAME filesystem as the destination, so ingest
        // with move_files=true renames files in instead of copying them.
        let tmp_dir = dst_path.as_ref().join(".reencode_tmp");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir)
            .map_err(|e| Error::UnSupported(format!("create SST staging dir: {e}")))?;
        let sst_opts = sst_writer_options();
        const ROLL_BYTES: u64 = 512 * 1024 * 1024;

        // 1) Non-versioned CFs: copy verbatim (src is already key-ascending).
        for &col in cols.iter().filter(|col| {
            !matches!(
                col,
                StorageTypeColumn::AddressToAccount | StorageTypeColumn::AddressToStorage
            )
        }) {
            let src_cf = src.cf_handle(col.to_str()).unwrap();
            let mut sink = SstSink::new(
                &sst_opts,
                tmp_dir.clone(),
                col.to_str().to_string(),
                ROLL_BYTES,
            );
            let mut n = 0usize;
            for item in src.iterator_cf_opt(src_cf, scan_ro(), IteratorMode::Start) {
                let (key, value) = item.map_err(Error::RocksDB)?;
                sink.put(&key, &value)?;
                n += 1;
            }
            let paths = sink.finish()?;
            if !paths.is_empty() {
                let cf = dst.cf_handle(col.to_str()).unwrap();
                dst.ingest_external_file_cf_opts(cf, &ingest_external_file_options(), paths)
                    .map_err(Error::RocksDB)?;
            }
            info!(target: "migrate", "reencode: copied {} {} records", n, col);
        }

        // 2) Versioned CFs: parallel sharded re-encode (tail rewrite + sentinel
        //    drop) into SSTs, then ingest. See `reencode_versioned_cf`.
        let (acc_kept, acc_dropped) = reencode_versioned_cf(
            &src,
            &dst,
            StorageTypeColumn::AddressToAccount,
            32,
            jobs,
            buffer_limit,
            &sst_opts,
            &tmp_dir,
            ROLL_BYTES,
        )?;
        info!(target: "migrate",
            "reencode: rewrote {} AddressToAccount records ({} u64::MAX sentinels dropped)",
            acc_kept, acc_dropped);
        let (sto_kept, sto_dropped) = reencode_versioned_cf(
            &src,
            &dst,
            StorageTypeColumn::AddressToStorage,
            64,
            jobs,
            buffer_limit,
            &sst_opts,
            &tmp_dir,
            ROLL_BYTES,
        )?;
        info!(target: "migrate",
            "reencode: rewrote {} AddressToStorage records ({} u64::MAX sentinels dropped)",
            sto_kept, sto_dropped);

        let _ = std::fs::remove_dir_all(&tmp_dir);

        // Mark the destination as inverted so the node auto-detects it at open.
        {
            let dst_cf1 = dst
                .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
                .unwrap();
            dst.put_cf(dst_cf1, ENCODING_MARKER_KEY, [1u8])
                .map_err(Error::RocksDB)?;
        }

        dst.flush().map_err(Error::RocksDB)?;
        info!(target: "migrate",
            "reencode: ingest done in {}, destination flushed and marked inverted",
            fmt_hms(start.elapsed().as_secs_f64()));

        // Release the raw handles (locks + fds) before the heavy compaction.
        drop(dst);
        drop(src);

        // Compact, like archive-init does: the ingested SSTs carry only default
        // table properties (no prefix bloom, non-partitioned index), and a
        // balanced LSM won't auto-compact — so rewrite them through the archive
        // CF options to regenerate the prefix bloom + partitioned index the
        // read path is tuned for. Reuses the memory-bounded range-segmented
        // `compact()`.
        info!(target: "migrate", "reencode: compacting destination (regenerates bloom/index)...");
        let compact_start = std::time::Instant::now();
        {
            let db = DataBaseRef::open(dst_path.as_ref(), cache_size, true, false);
            db.compact()?;
        }
        info!(target: "migrate",
            "reencode: compaction done in {}; total {}",
            fmt_hms(compact_start.elapsed().as_secs_f64()),
            fmt_hms(start.elapsed().as_secs_f64()));
        Ok(())
    }

    pub fn read_block_hash(&self, block_num: u64) -> Result<H256, Error> {
        let start = std::time::Instant::now();
        if let Some(store) = &self.v4 {
            let hash = store.block_hash(block_num)?;
            STORAGE_METRICS
                .read_block_hash_latency
                .record(start.elapsed().as_secs_f64());
            return Ok(hash.map_or(H256::ZERO, H256::from));
        }
        let block_num_to_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        let block_num_bytes = encode_block_num(block_num);
        let block_hash_bytes = self.db.get_pinned_cf_opt(
            block_num_to_block_hash_cf,
            block_num_bytes,
            &rocksdb_read_options(),
        )?;
        STORAGE_METRICS
            .read_block_hash_latency
            .record(start.elapsed().as_secs_f64());
        if block_hash_bytes.is_none() {
            return Ok(H256::ZERO);
        }
        let block_hash_bytes = block_hash_bytes.unwrap();
        let block_hash = H256::from_slice(block_hash_bytes.as_ref());
        Ok(block_hash)
    }

    pub fn read_block_info_arc(&self, block_hash: H256) -> Result<Option<Arc<BlockInfo>>, Error> {
        if let Some(info) = self
            .block_info_cache
            .as_ref()
            .and_then(|cache| cache.get(&block_hash))
        {
            STORAGE_METRICS.block_info_cache_hits.increment(1);
            return Ok(Some(info));
        }
        let info = match &self.block_index {
            Some(index) => self.read_block_info_by_number(index, block_hash)?,
            None => self.read_block_info_from_db(block_hash)?,
        }
        .map(Arc::new);
        if let (Some(cache), Some(info)) = (&self.block_info_cache, &info) {
            cache.insert(block_hash, Arc::clone(info));
        }
        Ok(info)
    }

    pub fn read_block_info(&self, block_hash: H256) -> Result<Option<BlockInfo>, Error> {
        Ok(self
            .read_block_info_arc(block_hash)?
            .map(|info| info.as_ref().clone()))
    }

    fn read_block_info_from_db(&self, block_hash: H256) -> Result<Option<BlockInfo>, Error> {
        let start = std::time::Instant::now();
        let block_hash_to_block_info_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
            .unwrap();
        let block_hash_bytes: [u8; 32] = block_hash.into();
        let block_info_bytes = self.db.get_pinned_cf_opt(
            block_hash_to_block_info_cf,
            block_hash_bytes,
            &rocksdb_read_options(),
        )?;
        STORAGE_METRICS
            .read_block_latency
            .record(start.elapsed().as_secs_f64());
        block_info_bytes
            .map(|bytes| decode_block_info(block_hash, &bytes))
            .transpose()
    }

    pub fn read_latest_block_hash(&self) -> Result<H256, Error> {
        let start = std::time::Instant::now();
        if let Some(store) = &self.v4 {
            // The head is the last block written, in memory or in the files.
            let hash = match store.head() {
                Some(head) => store.block_hash(head)?,
                None => None,
            };
            STORAGE_METRICS
                .read_latest_block_hash_latency
                .record(start.elapsed().as_secs_f64());
            return Ok(hash.map_or(H256::ZERO, H256::from));
        }
        let latest_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
            .unwrap();
        let block_hash_bytes =
            self.db
                .get_cf_opt(latest_block_hash_cf, [1u8], &rocksdb_read_options())?;
        STORAGE_METRICS
            .read_latest_block_hash_latency
            .record(start.elapsed().as_secs_f64());
        if block_hash_bytes.is_none() {
            return Ok(H256::ZERO);
        }
        let block_hash_bytes = block_hash_bytes.unwrap();
        let block_hash = H256::from_slice(block_hash_bytes.as_slice());
        Ok(block_hash)
    }

    /// Read a contract's raw code directly from disk, bypassing `self.code_cache`.
    pub(crate) fn read_code_uncached(&self, code_hash: H256) -> Result<Option<Bytes>, Error> {
        let start = std::time::Instant::now();
        let code_hash_bytes: [u8; 32] = code_hash.into();
        let code = match &self.v4 {
            Some(store) => store.code(&code_hash_bytes)?,
            None => {
                let hash_to_code_cf = self
                    .db
                    .cf_handle(StorageTypeColumn::HashToCode.to_str())
                    .unwrap();
                self.db
                    .get_cf_opt(hash_to_code_cf, code_hash_bytes, &rocksdb_read_options())?
            }
        };
        STORAGE_METRICS
            .read_code_latency
            .record(start.elapsed().as_secs_f64());
        Ok(code.map(Bytes::from))
    }

    /// Batched [`Self::read_code_uncached`] bypassing `self.code_cache`,
    /// deduplicating identical hashes within the batch so duplicate cold misses
    /// never perform redundant disk reads or decompressions.
    pub(crate) fn read_code_many_uncached(
        &self,
        hashes: &[H256],
    ) -> Result<Vec<Option<Bytes>>, Error> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut unique: Vec<H256> = Vec::with_capacity(hashes.len());
        let mut slot_to_unique: Vec<usize> = Vec::with_capacity(hashes.len());
        for &h in hashes {
            if let Some(pos) = unique.iter().position(|&u| u == h) {
                slot_to_unique.push(pos);
            } else {
                slot_to_unique.push(unique.len());
                unique.push(h);
            }
        }
        let unique_found: Vec<Option<Bytes>> = if unique.len() < udt::MIN_MULTIGET_KEYS {
            unique
                .iter()
                .map(|hash| self.read_code_uncached(*hash))
                .collect::<Result<Vec<_>, _>>()?
        } else if let Some(v4) = &self.v4 {
            let pending_hashes: Vec<&[u8; 32]> = unique.iter().map(|h| &h.0).collect();
            let start = std::time::Instant::now();
            let found = v4.code_many(&pending_hashes)?;
            STORAGE_METRICS
                .read_code_many_latency
                .record(start.elapsed().as_secs_f64());
            found.into_iter().map(|c| c.map(Bytes::from)).collect()
        } else {
            let cf = self
                .db
                .cf_handle(StorageTypeColumn::HashToCode.to_str())
                .unwrap();
            let start = std::time::Instant::now();
            let found = self.db.batched_multi_get_cf_opt(
                cf,
                unique.iter().map(|h| h.as_slice()),
                false,
                &rocksdb_read_options(),
            );
            STORAGE_METRICS
                .read_code_many_latency
                .record(start.elapsed().as_secs_f64());
            found
                .into_iter()
                .map(|code| Ok(code?.map(|code| Bytes::copy_from_slice(&code))))
                .collect::<Result<Vec<_>, Error>>()?
        };
        Ok(slot_to_unique
            .into_iter()
            .map(|idx| unique_found[idx].clone())
            .collect())
    }

    /// Look up `code_hash` through this database's local `code_cache`.
    /// Never consults the process-wide `AnalyzedCodeCache` unless `self.code_cache`
    /// already holds a positive per-DB entry (`Raw` or `AnalyzedRef`).
    fn lookup_cached_code(&self, code_hash: &H256) -> Option<Bytes> {
        let cache = self.code_cache.as_ref()?;
        match cache.get(code_hash)? {
            CachedCode::Raw(code) => {
                if crate::db::has_analyzed_code(code_hash) {
                    cache.insert(*code_hash, CachedCode::AnalyzedRef);
                }
                Some(code)
            }
            CachedCode::AnalyzedRef => {
                let found = crate::db::get_analyzed_raw_code(code_hash);
                if found.is_none() {
                    let _ = cache.remove_if(code_hash, |entry| {
                        matches!(entry, CachedCode::AnalyzedRef)
                            && !crate::db::has_analyzed_code(code_hash)
                    });
                }
                found
            }
        }
    }

    /// Insert raw bytecode into `self.code_cache` while preventing co-residency
    /// with `AnalyzedCodeCache` under concurrent raw and EVM promotions.
    fn insert_cached_raw(&self, code_hash: H256, code: Bytes) {
        let Some(cache) = &self.code_cache else {
            return;
        };
        if crate::db::has_analyzed_code(&code_hash) {
            cache.insert(code_hash, CachedCode::AnalyzedRef);
        } else {
            cache.insert(code_hash, CachedCode::Raw(code));
            if crate::db::has_analyzed_code(&code_hash) {
                cache.insert(code_hash, CachedCode::AnalyzedRef);
            }
        }
    }

    /// Replace any raw payload copy in `self.code_cache` with a zero-payload
    /// per-DB membership marker once `code_hash` is admitted to `AnalyzedCodeCache`.
    pub(crate) fn mark_code_analyzed(&self, code_hash: H256) {
        if let Some(cache) = &self.code_cache {
            cache.insert(code_hash, CachedCode::AnalyzedRef);
        }
    }

    /// Fallback raw cache admission when `AnalyzedCodeCache` is disabled or
    /// rejects an overweight contract.
    pub(crate) fn cache_raw_code(&self, code_hash: H256, code: Bytes) {
        self.insert_cached_raw(code_hash, code);
    }

    /// Read a contract's code by hash through the content-addressed cache.
    /// Only present codes are cached: an absent hash may be written by a
    /// later block commit, so negative results always re-check the CF.
    pub fn read_code(&self, code_hash: H256) -> Result<Option<Bytes>, Error> {
        if self.code_cache.is_some() {
            if let Some(code) = self.lookup_cached_code(&code_hash) {
                STORAGE_METRICS.code_cache_hits.increment(1);
                return Ok(Some(code));
            }
            STORAGE_METRICS.code_cache_misses.increment(1);
        }
        let Some(code) = self.read_code_uncached(code_hash)? else {
            return Ok(None);
        };
        self.insert_cached_raw(code_hash, code.clone());
        Ok(Some(code))
    }

    /// Read a contract's raw code for EVM analysis: consumes any existing cache
    /// hit in memory, and on a miss reads from disk without inserting `Raw`
    /// (since `AnalyzedCodeCache` immediately calls `mark_code_analyzed` or
    /// `cache_raw_code`).
    pub(crate) fn read_code_for_analysis(&self, code_hash: H256) -> Result<Option<Bytes>, Error> {
        if self.code_cache.is_some() {
            if let Some(code) = self.lookup_cached_code(&code_hash) {
                STORAGE_METRICS.code_cache_hits.increment(1);
                return Ok(Some(code));
            }
            STORAGE_METRICS.code_cache_misses.increment(1);
        }
        self.read_code_uncached(code_hash)
    }

    fn read_code_many_inner(
        &self,
        hashes: &[H256],
        cache_raw_on_miss: bool,
    ) -> Result<Vec<Option<Bytes>>, Error> {
        if self.code_cache.is_none() {
            return self.read_code_many_uncached(hashes);
        }
        let mut out: Vec<Option<Bytes>> = hashes
            .iter()
            .map(|hash| {
                let hit = self.lookup_cached_code(hash);
                if hit.is_some() {
                    STORAGE_METRICS.code_cache_hits.increment(1);
                }
                hit
            })
            .collect();
        let pending: Vec<usize> = out
            .iter()
            .enumerate()
            .filter_map(|(i, hit)| hit.is_none().then_some(i))
            .collect();
        if pending.is_empty() {
            return Ok(out);
        }
        STORAGE_METRICS
            .code_cache_misses
            .increment(pending.len() as u64);
        let pending_hashes: Vec<H256> = pending.iter().map(|&i| hashes[i]).collect();
        let found = self.read_code_many_uncached(&pending_hashes)?;
        for (i, code) in pending.into_iter().zip(found) {
            if cache_raw_on_miss {
                if let Some(ref code) = code {
                    self.insert_cached_raw(hashes[i], code.clone());
                }
            }
            out[i] = code;
        }
        Ok(out)
    }

    fn read_code_many(&self, hashes: &[H256]) -> Result<Vec<Option<Bytes>>, Error> {
        self.read_code_many_inner(hashes, true)
    }

    pub(crate) fn read_code_many_for_analysis(
        &self,
        hashes: &[H256],
    ) -> Result<Vec<Option<Bytes>>, Error> {
        self.read_code_many_inner(hashes, false)
    }

    pub fn read_latest_block_num(&self) -> Result<Option<u64>, Error> {
        let latest_hash = self.read_latest_block_hash()?;
        if latest_hash == H256::ZERO {
            return Ok(None);
        }
        let block_info = self.read_block_info_arc(latest_hash)?;
        match block_info {
            Some(block) => Ok(Some(block.header.number)),
            None => Ok(None),
        }
    }

    /// Build an SST file at `path` containing the `AddressToAccount` writes.
    ///
    /// REQUIRES: `sorted_writes` is strictly increasing by key (per
    /// BytewiseComparator). Caller must sort and (defensively) dedup-keep-last
    /// before calling. Empty `sorted_writes` produces no file (the SST writer
    /// rejects empty finishes); caller must guard.
    pub fn write_account_sst<P: AsRef<Path>>(
        &self,
        path: P,
        sorted_writes: &[([u8; 64], Vec<u8>)],
    ) -> Result<(), Error> {
        let opts = sst_writer_options();
        let mut writer = SstFileWriter::create(&opts);
        writer.open(path.as_ref())?;
        for (k, v) in sorted_writes {
            writer.put(k, v)?;
        }
        writer.finish()?;
        Ok(())
    }

    /// Build an SST file at `path` containing the `AddressToStorage` writes.
    /// Same preconditions as [`Self::write_account_sst`].
    pub fn write_storage_sst<P: AsRef<Path>>(
        &self,
        path: P,
        sorted_writes: &[([u8; 96], [u8; 32])],
    ) -> Result<(), Error> {
        let opts = sst_writer_options();
        let mut writer = SstFileWriter::create(&opts);
        writer.open(path.as_ref())?;
        for (k, v) in sorted_writes {
            writer.put(k, v)?;
        }
        writer.finish()?;
        Ok(())
    }

    /// Whether this is a schema v3 archive. Its versions cannot be
    /// bulk-loaded as SST files ([`Self::write_account_sst`]): RocksDB only
    /// ingests a file into a timestamped CF if its keys do not overlap the
    /// CF's, and a key's versions must be written in block order (a read
    /// stops at the first level holding a version at or below its height).
    pub fn is_schema_v3(&self) -> bool {
        self.udt
    }

    /// Whether this is a schema v4 archive (`docs/ArchiveSchemaV4.md`).
    pub fn is_schema_v4(&self) -> bool {
        self.v4.is_some()
    }

    /// Persist advisory runtime caches (such as the schema v4 page-cache
    /// hot-page snapshot) during graceful shutdown.
    pub fn on_shutdown(&self) {
        if let Some(v4) = &self.v4 {
            v4.save_page_cache_snapshot();
        }
    }

    /// Persist advisory runtime caches with an explicit reason (`"warmup"`,
    /// `"shutdown"`, etc.).
    pub fn save_page_cache_snapshot(&self, reason: &str) {
        if let Some(v4) = &self.v4 {
            v4.save_page_cache_snapshot_with_reason(reason);
        }
    }

    /// Report from the startup schema v4 `LEAFAGE_V4_HOT_PAGES` warmup pass,
    /// or `None` when not running on a schema v4 archive.
    pub fn page_cache_restore_report(&self) -> Option<v4::PageCacheRestoreReport> {
        self.v4.as_ref().map(|v4| v4.page_cache_restore_report())
    }

    /// Bounded sequential scan of recent schema v4 delta segments on local
    /// disk for Day-1 cold-start hot-key discovery.
    pub fn scan_recent_hot_keys(
        &self,
        max_blocks: u64,
        max_io_bytes: u64,
        max_accounts: usize,
        max_slots: usize,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Option<v4::RecentHotKeys> {
        self.v4.as_ref().map(|v4| {
            v4.scan_recent_hot_keys(max_blocks, max_io_bytes, max_accounts, max_slots, cancel)
        })
    }

    /// Whether account and storage versions can be bulk-loaded as SST files
    /// ([`Self::write_account_sst`]): only schemas v1 and v2. The others
    /// take them through write batches committed in block order.
    pub fn takes_version_ssts(&self) -> bool {
        !self.udt && self.v4.is_none()
    }

    /// Schema v4: write the memtable to segment files now (nothing of it
    /// is in a file before, and a store that closes drops it) and fold
    /// every segment into the base, at the pace of the store's options.
    pub fn v4_compact(&self) -> Result<(), Error> {
        let Some(store) = &self.v4 else {
            return Err(Error::UnSupported("not a schema v4 archive".into()));
        };
        store.flush()?;
        store.rewrite_base()
    }

    /// Schema v4, for tests: hold back the store's file set changes while
    /// the guard lives.
    #[cfg(test)]
    pub(crate) fn v4_crash_point(&self) -> impl Drop + '_ {
        self.v4.as_ref().unwrap().hold_publication()
    }

    /// Schema v4: (base files, base bytes, segments, delta bytes, index
    /// bytes in memory, filter bytes in memory).
    pub fn v4_sizes(&self) -> Option<(usize, u64, usize, u64, u64, u64)> {
        self.v4.as_ref().map(|s| s.sizes())
    }

    /// Ingest a list of pre-built SST files into the `AddressToAccount` CF.
    /// Files in `paths` must have non-overlapping key ranges among themselves
    /// (otherwise they all land in L0 anyway). Across calls the key ranges may
    /// overlap (and will, because address space is sparse but block_num
    /// progresses), so files cascade through L0.
    pub fn ingest_account_ssts(&self, paths: Vec<std::path::PathBuf>) -> Result<(), Error> {
        let cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
            .unwrap();
        let opts = ingest_external_file_options();
        self.db.ingest_external_file_cf_opts(cf, &opts, paths)?;
        Ok(())
    }

    /// Ingest a list of pre-built SST files into the `AddressToStorage` CF.
    pub fn ingest_storage_ssts(&self, paths: Vec<std::path::PathBuf>) -> Result<(), Error> {
        let cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let opts = ingest_external_file_options();
        self.db.ingest_external_file_cf_opts(cf, &opts, paths)?;
        Ok(())
    }

    pub fn flush(&self) -> Result<(), Error> {
        // Schema v4: the memtable becomes segments, with the infos of its
        // blocks.
        if let Some(store) = &self.v4 {
            return store.flush();
        }
        // Flush every named column family. `DB::flush()` from rocksdb-rs only
        // flushes the default CF (which we don't use), so it is unsafe to rely
        // on for durability — especially under bulk-load (WAL disabled), where
        // unflushed memtable contents are not recoverable on crash.
        //
        // Ordering matters: `LatestBlockHash` is a pointer into the content
        // CFs and MUST flush last. If we crash mid-flush after content CFs
        // are persisted but before the pointer is, resume reads the older
        // pointer from SST and replays the lost block range (idempotent,
        // since archive keys include block_num). The reverse order risks
        // committing a pointer to a block whose content was lost with the
        // memtable.
        for cf_type in [
            StorageTypeColumn::BlockHashToBlockInfo,
            StorageTypeColumn::BlockNumToBlockHash,
            StorageTypeColumn::BlockNumToBlockInfo,
            StorageTypeColumn::AddressToAccount,
            StorageTypeColumn::AddressToStorage,
            StorageTypeColumn::HashToCode,
            StorageTypeColumn::LatestBlockHash,
        ] {
            // `BlockNumToBlockInfo` is optional; schema v4 has no versioned
            // CFs.
            if let Some(cf) = self.db.cf_handle(cf_type.to_str()) {
                self.db.flush_cf(cf)?;
            }
        }
        Ok(())
    }

    pub fn compact(&self) -> Result<(), Error> {
        if self.v4.is_some() {
            return self.v4_compact();
        }
        // Compact each column family separately to reduce memory usage
        let column_families = [
            StorageTypeColumn::LatestBlockHash,
            StorageTypeColumn::BlockHashToBlockInfo,
            StorageTypeColumn::BlockNumToBlockHash,
            StorageTypeColumn::AddressToAccount,
            StorageTypeColumn::AddressToStorage,
            StorageTypeColumn::HashToCode,
            StorageTypeColumn::BlockNumToBlockInfo,
        ];

        // Force bottommost-level compaction. The archive bulk-load path
        // (`archive-init` and `db-migrate --reencode-inverted`) writes external
        // SST files via `SstFileWriter` whose options carry only compression —
        // NO prefix extractor, NO bloom filter, non-partitioned index (see
        // `sst_writer_options`). On ingest into a fresh/empty DB, RocksDB places
        // most of these files directly at the bottommost level. RocksDB's
        // default manual-compaction policy (`kIfHaveCompactionFilter`) then
        // SKIPS bottommost files that don't need merging, so those directly
        // ingested files are NEVER rewritten through the CF's block-based table
        // factory — they keep their default layout and stay filter-less forever.
        // For the archive read path this is fatal: the inverted-encoding forward
        // `Seek` relies on the per-CF prefix bloom to skip SSTs, and a file with
        // no prefix bloom cannot be skipped, so every account/storage lookup
        // must position inside these giant files. `kForce` guarantees the
        // bottommost level is rewritten, regenerating the prefix bloom +
        // partitioned index the read path is tuned for (and resizing the files
        // to `target_file_size_base`). This makes the final compact O(DB size)
        // once, which is the intended one-time cost of a bulk-load finalize.
        // Not `kForceOptimized`: in RocksDB 10.7 it can leave old bottommost
        // files that follow one this compaction has just written unrewritten
        // while reporting the range done.
        let compact_opts = Self::force_bottommost_compact_options();

        for cf_type in column_families {
            // `BlockNumToBlockInfo` is optional.
            let Some(cf) = self.db.cf_handle(cf_type.to_str()) else {
                continue;
            };
            info!(target: "archive_compact", "Compacting column family: {}", cf_type);

            match cf_type {
                StorageTypeColumn::AddressToAccount | StorageTypeColumn::AddressToStorage => {
                    self.compact_cf_in_ranges(cf_type)?;
                }
                _ => {
                    // Small column families can be compacted in one go
                    self.db
                        .compact_range_cf_opt(cf, None::<&[u8]>, None::<&[u8]>, &compact_opts);
                }
            }

            info!(target: "archive_compact", "Finished compacting column family: {}", cf_type);
        }

        Ok(())
    }

    /// `CompactOptions` used by every manual compaction in this module.
    ///
    /// The one setting that matters is `bottommost_level_compaction = kForce`:
    /// without it, externally-ingested SST files that landed at the bottommost
    /// level keep their (filter-less, non-partitioned-index) default layout,
    /// defeating the inverted-encoding read path. See [`Self::compact`] for the
    /// full rationale.
    fn force_bottommost_compact_options() -> CompactOptions {
        let mut opts = CompactOptions::default();
        opts.set_bottommost_level_compaction(BottommostLevelCompaction::Force);
        // Lets the range compactions of `compact_cf_in_ranges` run at once.
        opts.set_exclusive_manual_compaction(false);
        opts
    }

    /// Compacts a column family in `COMPACT_RANGES` ranges of about equal size,
    /// `COMPACT_WORKERS` at a time. Each range is a smaller compaction than the
    /// whole column family, which bounds memory.
    ///
    /// The split keys come from the bottommost files, which hold nearly all the
    /// data. Splitting on a fixed key prefix instead leaves one range far
    /// bigger than the rest, since a storage key starts with its contract's
    /// address hash and one big contract sits in one range; on BSC that range
    /// ran alone for over an hour after the others had finished.
    fn compact_cf_in_ranges(&self, cf_type: StorageTypeColumn) -> Result<(), Error> {
        const COMPACT_RANGES: usize = 64;
        const COMPACT_WORKERS: usize = 16;

        let name = cf_type.to_str();
        let files: Vec<_> = self
            .db
            .live_files()?
            .into_iter()
            .filter(|f| f.column_family_name == name)
            .collect();
        let bottom = files.iter().map(|f| f.level).max();
        // A v3 file's start key carries the 8-byte timestamp; compaction bounds don't.
        let ts_len = if self.udt { 8 } else { 0 };
        let bottom_files = files
            .into_iter()
            .filter(|f| Some(f.level) == bottom)
            .filter_map(|f| {
                let key = f.start_key?;
                Some((key[..key.len() - ts_len].to_vec(), f.size))
            })
            .collect();
        let splits = balanced_split_keys(bottom_files, COMPACT_RANGES);

        let bounds: Vec<Option<&[u8]>> = std::iter::once(None)
            .chain(splits.iter().map(|k| Some(k.as_slice())))
            .chain(std::iter::once(None))
            .collect();
        let ranges = bounds.len() - 1;
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..COMPACT_WORKERS.min(ranges) {
                scope.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= ranges {
                        break;
                    }
                    let cf = self.db.cf_handle(name).unwrap();
                    self.db.compact_range_cf_opt(
                        cf,
                        bounds[i],
                        bounds[i + 1],
                        &Self::force_bottommost_compact_options(),
                    );
                    info!(target: "archive_compact", "  Range {}/{} done", i + 1, ranges);
                });
            }
        });
        Ok(())
    }

    /// Post-compaction sanity check for the versioned archive CFs.
    ///
    /// rust-rocksdb's `compact_range_cf_opt` (and the underlying C
    /// `rocksdb_compact_range_cf_opt`) return `()` and DISCARD the
    /// `CompactRange` `Status`, so a manual compaction that fails midway (disk
    /// full, paused, I/O error) is invisible to [`Self::compact`] — it still
    /// returns `Ok(())`. For a repair entry point that is dangerous: a
    /// half-done compaction would be reported as a successful fix.
    ///
    /// We verify the *outcome* instead of trusting the (missing) status. After a
    /// forced full compaction, every SST in `AddressToAccount` /
    /// `AddressToStorage` must have been rewritten through the CF's block-based
    /// table factory — which regenerates the prefix bloom + partitioned index —
    /// and resized to `target_file_size_base` (128 MiB). An SST far larger than
    /// that is a raw bulk-load ingest (`SstFileWriter`, `ROLL_BYTES = 512 MiB`,
    /// no prefix bloom) that was never rewritten, so its presence means the
    /// compaction did not run to completion. Surface it as an error.
    ///
    /// Also logs a per-CF summary (file count / max size / total) so operators
    /// can see the LSM shape before/after.
    pub fn verify_archive_compacted(&self) -> Result<(), Error> {
        if self.v4.is_some() {
            return Ok(());
        }
        // 2x target_file_size_base (128 MiB). RocksDB may slightly exceed the
        // target for a single oversized key, but nothing legitimate approaches
        // 256 MiB under target_file_size_multiplier = 1; a ~512 MiB file is an
        // un-rewritten bulk-load ingest.
        const OVERSIZED_BYTES: usize = 256 * 1024 * 1024;

        let versioned = [
            StorageTypeColumn::AddressToAccount,
            StorageTypeColumn::AddressToStorage,
        ];
        let files = self.db.live_files()?;

        let mut oversized: Vec<&rocksdb::LiveFile> = Vec::new();
        for cf in versioned {
            let name = cf.to_str();
            let cf_files: Vec<_> = files
                .iter()
                .filter(|f| f.column_family_name == name)
                .collect();
            let count = cf_files.len();
            let total: usize = cf_files.iter().map(|f| f.size).sum();
            let max = cf_files.iter().map(|f| f.size).max().unwrap_or(0);
            info!(
                target: "archive_compact",
                "CF {} post-compaction: files={} total={}MiB max_file={}MiB",
                cf, count, total / (1024 * 1024), max / (1024 * 1024),
            );
            oversized.extend(cf_files.into_iter().filter(|f| f.size > OVERSIZED_BYTES));
        }

        if !oversized.is_empty() {
            let total: usize = oversized.iter().map(|f| f.size).sum();
            return Err(Error::UnSupported(format!(
                "archive compaction incomplete: {} oversized SST file(s) (~{}MiB) remain in the \
                 versioned CFs — they were never rewritten through the table factory and still \
                 lack the prefix bloom the read path depends on. The manual compaction likely \
                 failed silently (RocksDB CompactRange discards its Status). Check the logs and \
                 free disk, then re-run.",
                oversized.len(),
                total / (1024 * 1024),
            )));
        }
        Ok(())
    }
}

/// The accounts of a schema v4 archive at its head, by address: those
/// deleted there are left out, as on v3.
fn v4_accounts(store: &v4::Store) -> impl Iterator<Item = Result<(H256, NewAccount), Error>> {
    let mut latest = store.latest(false).map_err(Some);
    std::iter::from_fn(move || loop {
        let scan = match &mut latest {
            Ok(scan) => scan,
            Err(e) => return e.take().map(Err),
        };
        let r = match scan.next() {
            Ok(Some(r)) => r,
            Ok(None) => return None,
            Err(e) => {
                latest = Err(None);
                return Some(Err(e));
            }
        };
        let (nonce, balance, code_hash) = match r.val {
            v4::Val::Deleted => continue,
            v4::Val::Account {
                nonce,
                balance,
                code_hash,
            } => (nonce, balance, code_hash),
            v4::Val::Storage(_) => {
                latest = Err(None);
                return Some(Err(Error::ArchiveV4(
                    "a slot among the accounts of a schema v4 archive".into(),
                )));
            }
        };
        let address = H256::from_slice(&r.key[..32]);
        // Written normalized, as the reads give it.
        return Some(Ok((
            address,
            NewAccount {
                address,
                balance: U256::from_be_bytes(balance),
                nonce,
                code_hash: H256::from(code_hash),
            },
        )));
    })
}

/// The slots of a schema v4 archive at its head, by address and slot:
/// those that are zero there are left out, as on v3.
fn v4_storage(store: &v4::Store) -> impl Iterator<Item = Result<(H256, H256, U256), Error>> {
    let mut latest = store.latest(true).map_err(Some);
    std::iter::from_fn(move || loop {
        let scan = match &mut latest {
            Ok(scan) => scan,
            Err(e) => return e.take().map(Err),
        };
        let r = match scan.next() {
            Ok(Some(r)) => r,
            Ok(None) => return None,
            Err(e) => {
                latest = Err(None);
                return Some(Err(e));
            }
        };
        let v4::Val::Storage(value) = r.val else {
            latest = Err(None);
            return Some(Err(Error::ArchiveV4(
                "an account among the slots of a schema v4 archive".into(),
            )));
        };
        let value = U256::from_be_bytes(value);
        if value.is_zero() {
            continue;
        }
        return Some(Ok((
            H256::from_slice(&r.key[..32]),
            H256::from_slice(&r.key[32..64]),
            value,
        )));
    })
}

/// The code of a schema v4 archive, by hash.
fn v4_codes(store: &v4::Store) -> impl Iterator<Item = Result<(H256, Bytes), Error>> {
    let mut codes = store.codes().map_err(Some);
    std::iter::from_fn(move || {
        let scan = match &mut codes {
            Ok(scan) => scan,
            Err(e) => return e.take().map(Err),
        };
        match scan.next() {
            Ok(Some((hash, code))) => Some(Ok((H256::from(hash), Bytes::from(code)))),
            Ok(None) => None,
            Err(e) => {
                codes = Err(None);
                Some(Err(e))
            }
        }
    })
}

/// The span a schema v4 read proves: from the version read (0 if none) up
/// to the block before the key's next version, as far as the reader's view
/// reaches. Also whether that next version is what ended it.
fn v4_span<V>(
    read: &v4::Read,
    version: Option<u64>,
    value: V,
    view: &state_cache::ReadView,
) -> (Span<V>, bool) {
    (
        Span {
            lo: version.unwrap_or(0),
            hi: (read.next - 1).min(view.head()),
            found: version.is_some(),
            value,
        },
        read.next <= view.head(),
    )
}

/// Picks keys from `(start key, size)` file entries that cut the files into
/// about `ranges` runs of at most `total / ranges` each, or one file where a
/// file alone is bigger.
fn balanced_split_keys(mut files: Vec<(Vec<u8>, usize)>, ranges: usize) -> Vec<Vec<u8>> {
    files.sort();
    let total: usize = files.iter().map(|(_, size)| size).sum();
    let step = total.div_ceil(ranges).max(1);
    let mut splits: Vec<Vec<u8>> = Vec::new();
    let mut run = 0;
    for (key, size) in files {
        if run > 0 && run + size > step && splits.last() != Some(&key) {
            splits.push(key);
            run = 0;
        }
        run += size;
    }
    splits
}

/// Read options for the latest-state scans in [`LatestStateDBIterator`].
///
/// `total_order_seek` is what lets those scans seek past a key's older
/// versions: the versioned CFs carry a fixed-prefix extractor, and without it
/// a seek is only promised to find keys sharing the prefix it was built for.
/// `readahead` is for the walking variants, which read every record on disk.
fn latest_state_scan_read_options(readahead: bool) -> ReadOptions {
    let mut read_options = ReadOptions::default();
    read_options.set_verify_checksums(false);
    read_options.set_total_order_seek(true);
    if readahead {
        read_options.set_readahead_size(16 * 1024 * 1024);
    }
    read_options
}

/// The smallest key that sorts after every key beginning with `prefix`, or
/// `None` when `prefix` is all `0xff` and nothing sorts after it.
fn key_after_prefix(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut key = prefix.to_vec();
    while let Some(last) = key.pop() {
        if last != u8::MAX {
            key.push(last + 1);
            return Some(key);
        }
    }
    None
}

/// How much of a key's version tail the latest-state scans read before they
/// seek past the rest of it. `next()` inside an open block is far cheaper than
/// a fresh seek — on an archive whose keys hold a single version, seeking after
/// every record measured about 6x slower than plain forward iteration — so a
/// short tail is cheaper read than skipped, and only a longer one earns a seek.
const MAX_TAIL_WALK: usize = 8;

/// Whether the latest-state scans may seek past a key's older versions instead
/// of reading them. Only the inverted (newest-first) encoding puts the record
/// they keep first; under legacy encoding the newest is the last one, which
/// cannot be found without reading the tail. The version-level debug hook logs
/// each record a scan sees, including the ones it discards, so it keeps the
/// walk as well.
fn skip_version_tails() -> bool {
    inverted_block_encoding() && MIGRATE_DEBUG_ADDR_HASH.is_none()
}

/// The two latest-state scans, in the variant that reads every version
/// ([`skip_version_tails`] explains when each is used).
/// Owns a RocksDB column-family iterator together with an `Arc<DataBaseInner>`
/// keepalive. Field declaration order ensures `iter` drops before `_db`.
struct OwnedCfIter {
    iter: rocksdb::DBIteratorWithThreadMode<'static, DB>,
    _db: Arc<DataBaseInner>,
}

impl OwnedCfIter {
    fn new(
        db: Arc<DataBaseInner>,
        column: StorageTypeColumn,
        read_options: ReadOptions,
        mode: IteratorMode<'_>,
    ) -> Self {
        let cf = db.db.cf_handle(column.to_str()).unwrap();
        let iter = db.db.iterator_cf_opt(cf, read_options, mode);
        // SAFETY: `db.db` lives on the heap inside `Arc<DataBaseInner>` and is
        // never moved or dropped before `iter` because `iter` precedes `_db` in
        // `OwnedCfIter`'s field declaration order.
        let iter = unsafe {
            std::mem::transmute::<
                rocksdb::DBIteratorWithThreadMode<'_, DB>,
                rocksdb::DBIteratorWithThreadMode<'static, DB>,
            >(iter)
        };
        Self { iter, _db: db }
    }

    fn set_mode(&mut self, mode: IteratorMode<'_>) {
        self.iter.set_mode(mode);
    }
}

impl Iterator for OwnedCfIter {
    type Item = Result<(Box<[u8]>, Box<[u8]>), rocksdb::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.iter.next()
    }
}

impl DataBaseRef {
    /// account address -> raw account
    /// Returns the latest state for each address (the record with highest block_num)
    fn account_iter_walking(&self) -> impl Iterator<Item = Result<(H256, NewAccount), Error>> {
        // Records for the same address are consecutive. The newest version is
        // the FIRST record of the prefix under inverted (newest-first) encoding,
        // and the LAST record under legacy ascending encoding.
        let inverted = inverted_block_encoding();
        let mut iter = OwnedCfIter::new(
            self.db.arc(),
            StorageTypeColumn::AddressToAccount,
            latest_state_scan_read_options(true),
            IteratorMode::Start,
        )
        .peekable();

        // Address prefix whose newest version has already been handled (inverted).
        let mut consumed_prefix: Option<[u8; 32]> = None;

        std::iter::from_fn(move || {
            loop {
                let item = iter.next()?;
                if item.is_err() {
                    return Some(Err(Error::RocksDB(item.unwrap_err())));
                }
                let (key, value) = item.unwrap();
                let address_bytes: [u8; 32] = key[..32].try_into().unwrap();

                // Orphaned pre-#104 dual-write latest pointer (address ‖ u64::MAX);
                // not a real version. Legacy mode only (see helper docs).
                let is_sentinel = !inverted && is_dual_write_sentinel_tail(&key[32..64]);

                let is_newest = if inverted {
                    // First record of the prefix is newest.
                    let newest = consumed_prefix != Some(address_bytes);
                    consumed_prefix = Some(address_bytes);
                    newest
                } else {
                    // Last *real* record of the prefix is newest. A trailing
                    // dual-write sentinel is skipped below, so a record whose
                    // only successor is that sentinel is still the newest.
                    match iter.peek() {
                        Some(Ok((next_key, _))) => {
                            next_key[..32] != address_bytes
                                || is_dual_write_sentinel_tail(&next_key[32..64])
                        }
                        Some(Err(_)) => true,
                        None => true,
                    }
                };
                // Migration debug: log every on-disk version of the target
                // account (including skipped ones).
                if let Some(target) = MIGRATE_DEBUG_ADDR_HASH.as_ref() {
                    if &key[..32] == target {
                        let empty = value.as_ref().is_empty();
                        let action = if is_sentinel {
                            "skip(u64::MAX dual-write sentinel)".to_string()
                        } else if !is_newest {
                            "skip(older version)".to_string()
                        } else if empty {
                            "skip(deleted = absent at head)".to_string()
                        } else {
                            let acc = SlimAccount::decode(&mut value.as_ref()).unwrap();
                            format!(
                                "EMIT -> snapshot (nonce={}, balance={})",
                                acc.nonce, acc.balance
                            )
                        };
                        debug!(target: "migrate_debug",
                            "account key=0x{} tail=0x{} block={} newest={} -> {}",
                            alloy::hex::encode(&key[..]),
                            alloy::hex::encode(&key[32..64]),
                            debug_decode_block_num(&key[32..64]), is_newest, action);
                    }
                }

                // Never emit the orphaned dual-write sentinel; the real newest
                // record (greatest real height) is selected instead.
                if is_sentinel {
                    continue;
                }
                if !is_newest {
                    continue;
                }

                let mut raw_account_slice = value.as_ref();
                // Newest version is a deletion -> account absent at tip.
                if raw_account_slice.is_empty() {
                    continue;
                }

                let address = H256::from_slice(&address_bytes);
                let raw_account = SlimAccount::decode(&mut raw_account_slice).unwrap();
                let account = NewAccount {
                    address,
                    balance: raw_account.balance,
                    nonce: raw_account.nonce,
                    code_hash: if raw_account.code_hash.is_zero() {
                        KECCAK256_EMPTY.0.into()
                    } else {
                        raw_account.code_hash
                    },
                };
                return Some(Ok((address, account)));
            }
        })
    }

    /// The first record of every distinct `PREFIX_LEN`-byte key prefix in
    /// `column`, with each prefix's version tail skipped. Under inverted
    /// (newest-first) encoding that first record is the newest version, which
    /// is the one the latest-state scans keep; [`skip_version_tails`] is what
    /// decides that they may use this.
    ///
    /// Skipping a tail walks it and falls back to a seek, so that a prefix with
    /// a single version stays sequential ([`MAX_TAIL_WALK`] has the numbers)
    /// while a deep history still costs one seek instead of its whole length.
    fn tip_of_each_prefix<const PREFIX_LEN: usize>(
        &self,
        column: StorageTypeColumn,
    ) -> impl Iterator<Item = Result<([u8; PREFIX_LEN], Box<[u8]>), Error>> {
        let mut iter = OwnedCfIter::new(
            self.db.arc(),
            column,
            latest_state_scan_read_options(false),
            IteratorMode::Start,
        );
        // The first record of the next prefix, already read while walking the
        // previous prefix's tail.
        let mut pending: Option<Result<(Box<[u8]>, Box<[u8]>), rocksdb::Error>> = None;
        // Set once the scan has passed the last prefix it can seek beyond.
        let mut done = false;

        std::iter::from_fn(move || {
            if done {
                return None;
            }
            let (key, value) = match pending.take().or_else(|| iter.next())? {
                Ok(item) => item,
                Err(err) => return Some(Err(Error::RocksDB(err))),
            };
            let prefix: [u8; PREFIX_LEN] = key[..PREFIX_LEN].try_into().unwrap();

            let mut walked = 0usize;
            loop {
                match iter.next() {
                    None => {
                        done = true;
                        break;
                    }
                    Some(Err(err)) => {
                        // Surfaced on the next call, after this record.
                        pending = Some(Err(err));
                        break;
                    }
                    Some(Ok((next_key, next_value))) => {
                        if next_key[..PREFIX_LEN] != prefix[..] {
                            pending = Some(Ok((next_key, next_value)));
                            break;
                        }
                        walked += 1;
                        if walked >= MAX_TAIL_WALK {
                            match key_after_prefix(&prefix) {
                                Some(next_prefix) => iter
                                    .set_mode(IteratorMode::From(&next_prefix, Direction::Forward)),
                                // Nothing sorts after an all-0xff prefix:
                                // everything left in the CF is an older version
                                // of it.
                                None => done = true,
                            }
                            break;
                        }
                    }
                }
            }

            Some(Ok((prefix, value)))
        })
    }

    /// `account_iter` over an inverted (newest-first) archive: the first record
    /// of an address is the one the snapshot keeps, so the rest of that
    /// address's versions are skipped rather than decoded. On an archive with
    /// deep histories that is most of the column family.
    fn account_iter_skipping_tails(
        &self,
    ) -> impl Iterator<Item = Result<(H256, NewAccount), Error>> {
        self.tip_of_each_prefix::<32>(StorageTypeColumn::AddressToAccount)
            .filter_map(|record| {
                let (address_bytes, value) = match record {
                    Ok(record) => record,
                    Err(err) => return Some(Err(err)),
                };
                let mut raw_account_slice = value.as_ref();
                // Newest version is a deletion -> account absent at tip.
                if raw_account_slice.is_empty() {
                    return None;
                }
                let address = H256::from_slice(&address_bytes);
                let raw_account = SlimAccount::decode(&mut raw_account_slice).unwrap();
                Some(Ok((
                    address,
                    NewAccount {
                        address,
                        balance: raw_account.balance,
                        nonce: raw_account.nonce,
                        code_hash: if raw_account.code_hash.is_zero() {
                            KECCAK256_EMPTY.0.into()
                        } else {
                            raw_account.code_hash
                        },
                    },
                )))
            })
    }

    /// account address | storage index -> storage value
    /// Returns the latest state for each (address, index) pair (the record with highest block_num)
    fn storage_iter_walking(&self) -> impl Iterator<Item = Result<(H256, H256, U256), Error>> {
        // Records for the same (address, index) are consecutive. The newest is
        // the FIRST record of the prefix under inverted encoding, the LAST under
        // legacy ascending encoding.
        let inverted = inverted_block_encoding();
        let mut iter = OwnedCfIter::new(
            self.db.arc(),
            StorageTypeColumn::AddressToStorage,
            latest_state_scan_read_options(true),
            IteratorMode::Start,
        )
        .peekable();

        // (address || index) prefix whose newest has been handled (inverted).
        let mut consumed_prefix: Option<[u8; 64]> = None;

        std::iter::from_fn(move || {
            loop {
                let item = iter.next()?;
                if item.is_err() {
                    return Some(Err(Error::RocksDB(item.unwrap_err())));
                }
                let (key, value) = item.unwrap();
                let prefix: [u8; 64] = key[..64].try_into().unwrap(); // address || index

                // Orphaned pre-#104 dual-write latest pointer
                // (address ‖ slot ‖ u64::MAX); not a real version.
                let is_sentinel = !inverted && is_dual_write_sentinel_tail(&key[64..96]);

                let is_newest = if inverted {
                    let newest = consumed_prefix != Some(prefix);
                    consumed_prefix = Some(prefix);
                    newest
                } else {
                    // Last *real* record of the prefix is newest; a trailing
                    // dual-write sentinel (skipped below) doesn't count.
                    match iter.peek() {
                        Some(Ok((next_key, _))) => {
                            next_key[..64] != prefix
                                || is_dual_write_sentinel_tail(&next_key[64..96])
                        }
                        Some(Err(_)) => true,
                        None => true,
                    }
                };
                // Migration debug: log every on-disk version of the target
                // address's slots (including ones we skip), so a wrong/missing
                // slot can be traced to what's actually on disk.
                if let Some(target) = MIGRATE_DEBUG_ADDR_HASH.as_ref() {
                    if &key[..32] == target {
                        let val = U256::from_be_slice(value.as_ref());
                        let action = if is_sentinel {
                            "skip(u64::MAX dual-write sentinel)"
                        } else if !is_newest {
                            "skip(older version)"
                        } else if val == U256::ZERO {
                            "skip(zero = empty at head, dropped from snapshot)"
                        } else {
                            "EMIT -> snapshot"
                        };
                        debug!(target: "migrate_debug",
                            "storage key=0x{} tail=0x{} slot={} block={} value={} newest={} -> {}",
                            alloy::hex::encode(&key[..]),
                            alloy::hex::encode(&key[64..96]),
                            H256::from_slice(&key[32..64]),
                            debug_decode_block_num(&key[64..96]),
                            val, is_newest, action);
                    }
                }

                // Never emit the orphaned dual-write sentinel.
                if is_sentinel {
                    continue;
                }
                if !is_newest {
                    continue;
                }

                let storage_value = U256::from_be_slice(value.as_ref());
                // Newest version is zero -> slot empty at tip.
                if storage_value == U256::ZERO {
                    continue;
                }

                let address = H256::from_slice(&prefix[..32]);
                let storage_key = H256::from_slice(&prefix[32..64]);
                return Some(Ok((address, storage_key, storage_value)));
            }
        })
    }

    /// `storage_iter` over an inverted (newest-first) archive; the counterpart
    /// of [`account_iter_skipping_tails`](Self::account_iter_skipping_tails),
    /// keyed by address ‖ index instead of address alone.
    fn storage_iter_skipping_tails(
        &self,
    ) -> impl Iterator<Item = Result<(H256, H256, U256), Error>> {
        // The prefix here is address || index.
        self.tip_of_each_prefix::<64>(StorageTypeColumn::AddressToStorage)
            .filter_map(|record| {
                let (prefix, value) = match record {
                    Ok(record) => record,
                    Err(err) => return Some(Err(err)),
                };
                let storage_value = U256::from_be_slice(value.as_ref());
                // Newest version is zero -> slot empty at tip.
                if storage_value == U256::ZERO {
                    return None;
                }
                Some(Ok((
                    H256::from_slice(&prefix[..32]),
                    H256::from_slice(&prefix[32..64]),
                    storage_value,
                )))
            })
    }
}

impl LatestStateDBIterator for DataBaseRef {
    /// account address -> raw account
    /// Returns the latest state for each address (the record with highest block_num)
    fn account_iter(&self) -> impl Iterator<Item = Result<(H256, NewAccount), Error>> {
        let iter: Box<dyn Iterator<Item = Result<(H256, NewAccount), Error>> + '_> =
            if let Some(store) = &self.v4 {
                Box::new(v4_accounts(store))
            } else if skip_version_tails() {
                Box::new(self.account_iter_skipping_tails())
            } else {
                Box::new(self.account_iter_walking())
            };
        iter
    }

    /// code hash -> code
    fn code_iter(&self) -> impl Iterator<Item = Result<(H256, Bytes), Error>> {
        if let Some(store) = &self.v4 {
            let codes: Box<dyn Iterator<Item = Result<(H256, Bytes), Error>> + '_> =
                Box::new(v4_codes(store));
            return codes;
        }
        Box::new(
            self.db
                .iterator_cf_opt(
                    self.db
                        .cf_handle(StorageTypeColumn::HashToCode.to_str())
                        .unwrap(),
                    rocksdb_read_options(),
                    IteratorMode::Start,
                )
                .map(|item| {
                    if item.is_err() {
                        return Err(Error::RocksDB(item.unwrap_err()));
                    }
                    let (key, value) = item.unwrap();
                    let code_hash = H256::from_slice(key.as_ref());
                    Ok((code_hash, Bytes::from(value)))
                }),
        )
    }

    /// account address | storage index -> storage value
    /// Returns the latest state for each (address, index) pair (the record with highest block_num)
    fn storage_iter(&self) -> impl Iterator<Item = Result<(H256, H256, U256), Error>> {
        let iter: Box<dyn Iterator<Item = Result<(H256, H256, U256), Error>> + '_> =
            if let Some(store) = &self.v4 {
                Box::new(v4_storage(store))
            } else if skip_version_tails() {
                Box::new(self.storage_iter_skipping_tails())
            } else {
                Box::new(self.storage_iter_walking())
            };
        iter
    }
}

impl BlockIterator for DataBaseRef {
    fn block_info_iter(&self) -> impl Iterator<Item = Result<BlockInfo, Error>> {
        if let Some(store) = &self.v4 {
            let infos: Box<dyn Iterator<Item = Result<BlockInfo, Error>> + '_> =
                Box::new(v4_block_hashes(store).map(move |block| {
                    let (number, hash) = block?;
                    let (_, info) = store.block(number)?.ok_or_else(|| {
                        Error::ArchiveV4(format!("block {number} is gone while it is read"))
                    })?;
                    decode_block_info(hash, &info)
                }));
            return infos;
        }
        Box::new(self.block_info_iter_rocks())
    }

    fn block_hash_iter(&self) -> impl Iterator<Item = Result<(u64, H256), Error>> {
        if let Some(store) = &self.v4 {
            let hashes: Box<dyn Iterator<Item = Result<(u64, H256), Error>> + '_> =
                Box::new(v4_block_hashes(store));
            return hashes;
        }
        Box::new(self.block_hash_iter_rocks())
    }
}

/// The number and hash of every block of a schema v4 archive, in order.
fn v4_block_hashes(store: &v4::Store) -> impl Iterator<Item = Result<(u64, H256), Error>> + '_ {
    let mut buffered = std::collections::VecDeque::new();
    let (mut from, mut done) = (0u64, false);
    std::iter::from_fn(move || loop {
        if let Some(block) = buffered.pop_front() {
            return Some(Ok(block));
        }
        if done {
            return None;
        }
        let head = store.head()?;
        let to = from.saturating_add(1 << 16);
        if let Err(e) = store.scan_block_prefixes(from, to, &mut |number, _| {
            match store.block_hash(number)? {
                Some(hash) => buffered.push_back((number, H256::from(hash))),
                None => {}
            }
            Ok(())
        }) {
            done = true;
            return Some(Err(e));
        }
        done = to > head;
        from = to;
    })
}

impl DataBaseRef {
    fn block_info_iter_rocks(&self) -> impl Iterator<Item = Result<BlockInfo, Error>> + '_ {
        // Without `BlockHashToBlockInfo`, its records lead the values of
        // `BlockNumToBlockInfo`.
        let (cf, hash_in_value) = match self
            .db
            .cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
        {
            Some(cf) => (cf, false),
            None => (
                self.db
                    .cf_handle(StorageTypeColumn::BlockNumToBlockInfo.to_str())
                    .unwrap(),
                true,
            ),
        };
        self.db
            .iterator_cf_opt(cf, rocksdb_read_options(), IteratorMode::Start)
            .map(move |item| {
                let (key, value) = item?;
                let (hash, info) = if hash_in_value {
                    value.split_at(32)
                } else {
                    (&key[..], &value[..])
                };
                decode_block_info(H256::from_slice(hash), info)
            })
    }

    fn block_hash_iter_rocks(&self) -> impl Iterator<Item = Result<(u64, H256), Error>> + '_ {
        self.db
            .iterator_cf_opt(
                self.db
                    .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
                    .unwrap(),
                rocksdb_read_options(),
                IteratorMode::Start,
            )
            .map(|item| {
                if item.is_err() {
                    return Err(Error::RocksDB(item.unwrap_err()));
                }
                let (key, value) = item.unwrap();
                let block_num: u64 = U256::from_be_slice(key.as_ref()).try_into().unwrap();
                let block_hash = H256::from_slice(value.as_ref());
                Ok((block_num, block_hash))
            })
    }
}

impl StateDBProvider for Arc<DataBaseRef> {
    type StateDBReadWrite = StateDB;
    fn db_at(&self, block_id: BlockId) -> Result<Option<Self::StateDBReadWrite>, Error> {
        let block_num: u64;
        let cached_block_info: Option<Arc<BlockInfo>>;
        match block_id {
            BlockId::Hash(hash) => {
                let info = self.read_block_info_arc(hash.block_hash)?;
                if info.is_none() {
                    return Ok(None);
                }
                let info = info.unwrap();
                block_num = info.header.number;
                cached_block_info = Some(info);
            }
            BlockId::Number(block_number_or_tag) => match block_number_or_tag {
                BlockNumberOrTag::Latest | BlockNumberOrTag::Pending => {
                    // The latest hash's block info already carries the number,
                    // so resolve with one hash read + one info read instead of
                    // going num → hash → info again on top of
                    // read_latest_block_num (which reads both a first time).
                    // The latest pointer is the single source of truth here:
                    // BlockNumToBlockHash is written in the same atomic batch,
                    // so re-verifying it would only re-read what commit()
                    // already guarantees.
                    let latest_hash = self.read_latest_block_hash()?;
                    let info = if latest_hash == H256::ZERO {
                        None
                    } else {
                        self.read_block_info_arc(latest_hash)?
                    };
                    match info {
                        Some(info) => {
                            block_num = info.header.number;
                            cached_block_info = Some(info);
                        }
                        None => {
                            block_num = 0;
                            cached_block_info = None;
                        }
                    }
                }
                BlockNumberOrTag::Number(num) => {
                    block_num = num;
                    let block_hash = self.read_block_hash(num)?;
                    if block_hash == H256::ZERO {
                        return Ok(None);
                    }
                    let info = self.read_block_info_arc(block_hash)?;
                    if info.is_none() {
                        return Ok(None);
                    }
                    cached_block_info = Some(info.unwrap());
                }
                _ => return Err(Error::UnsupportedBlockId(block_id)),
            },
        }

        let (iterators, cache_view) = new_state_iterators(self, block_num);

        // Register with iterator tracker if enabled
        let (tracker_id, timed_out) = if ITERATOR_TRACKER.is_enabled() && self.takes_version_ssts()
        {
            let id = next_statedb_id();
            let flag = ITERATOR_TRACKER.register(id, block_num, iterators.clone());
            (Some(id), Some(flag))
        } else {
            (None, None)
        };

        Ok(Some(StateDB {
            db: self.clone(),
            block_num,
            block_info: cached_block_info,
            iterators,
            cache_view,
            tracker_id,
            timed_out,
            udt: self.udt.then(|| udt::UdtReader::new(block_num)),
            udt_head: std::sync::OnceLock::new(),
        }))
    }

    fn on_shutdown(&self) {
        DataBaseRef::on_shutdown(self);
    }
}

/// Seek the greatest version `<= block_num` of `address`'s account: the
/// account (`None` if never written or deleted) and the version found. Leaves
/// the iterator on that version.
fn seek_account(
    account_iter: &mut rocksdb::DBRawIteratorWithThreadMode<'static, DB>,
    address: H256,
    block_num: u64,
) -> Result<(Option<NewAccount>, Option<u64>), Error> {
    let start = std::time::Instant::now();
    let target_key = encode_account_key(address, block_num);
    // Greatest version <= block_num: inverted encoding -> smallest key >=
    // target (forward seek); legacy ascending -> largest key <= target
    // (seek_for_prev). See archive_encoding module docs.
    if inverted_block_encoding() {
        account_iter.seek(target_key);
    } else {
        account_iter.seek_for_prev(target_key);
    }
    STORAGE_METRICS
        .read_account_latency
        .record(start.elapsed().as_secs_f64());
    let Some(raw_key_bytes) = account_iter.key() else {
        // No key at or after the target, unless the seek failed: never report
        // (or cache) an error as absence.
        account_iter.status()?;
        return Ok((None, None));
    };
    if address.as_slice() != &raw_key_bytes[..32] {
        return Ok((None, None));
    }
    let version = Some(decode_version_tail(&raw_key_bytes[32..64]));
    Ok((
        decode_account(address, account_iter.value().unwrap()),
        version,
    ))
}

/// Decode an `AddressToAccount` value: slim RLP, empty when deleted.
fn decode_account(address: H256, raw: &[u8]) -> Option<NewAccount> {
    decode_cached_account(raw).map(|account| account.with_address(address))
}

fn decode_cached_account(mut raw: &[u8]) -> Option<CachedAccount> {
    if raw.is_empty() {
        return None;
    }
    let account = SlimAccount::decode(&mut raw).unwrap();
    Some(CachedAccount {
        balance: account.balance,
        nonce: account.nonce,
        code_hash: if account.code_hash.is_zero() {
            KECCAK256_EMPTY.0.into()
        } else {
            account.code_hash
        },
    })
}

/// Decode an `AddressToStorage` value: big-endian, possibly without leading
/// zeros; empty is zero.
#[inline]
fn decode_storage(raw: &[u8]) -> U256 {
    if raw.is_empty() {
        U256::ZERO
    } else {
        U256::from_be_slice(raw)
    }
}

/// After a seek landed on the version of `prefix` read at `block`, step the
/// iterator back to the key's next newer version (inverted encoding sorts
/// versions newest-first). Returns the last block the read value is known to
/// hold at, never above `head` (`block <= head`): the block before the next
/// version, else `head`; and whether that next version is what ended it.
/// Falls back to `block` if the iterator errors.
fn newer_version_bound(
    iter: &mut rocksdb::DBRawIteratorWithThreadMode<'static, DB>,
    prefix: &[u8],
    block: u64,
    head: u64,
) -> (u64, bool) {
    debug_assert!(inverted_block_encoding() && block <= head);
    iter.prev();
    match iter.key() {
        Some(raw) if raw.len() == prefix.len() + 32 && raw[..prefix.len()] == *prefix => {
            let before_next = decode_version_tail(&raw[prefix.len()..]).saturating_sub(1);
            if before_next <= head {
                (before_next.max(block), true)
            } else {
                // A version committed after the reader took its head.
                (head, false)
            }
        }
        Some(_) => (head, false),
        None if iter.status().is_ok() => (head, false),
        None => (block, false),
    }
}

/// Create the account and storage iterators of a state handle at
/// `block_num`, and the state cache view they read under (`None` if the
/// cache is off or the block is above the head).
fn new_state_iterators(
    db: &Arc<DataBaseRef>,
    block_num: u64,
) -> (Arc<SharedIterators>, Option<state_cache::ReadView>) {
    disable_perf_counters();
    // Take the head before creating the iterators, so they see every block
    // up to it.
    let cache_view = db
        .state_cache
        .as_ref()
        .and_then(|cache| cache.view(block_num));
    if !db.takes_version_ssts() {
        // Reads are point lookups (timestamped on v3, in the v4 store); no
        // iterator to hold or time out.
        return (SharedIterators::empty(), cache_view);
    }
    let rocks = db.db.get();
    let address_to_account_cf = rocks
        .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
        .unwrap();
    let account_iterator = rocks.raw_iterator_cf_opt(address_to_account_cf, rocksdb_read_options());
    let address_to_storage_cf = rocks
        .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
        .unwrap();
    let storage_iterator = rocks.raw_iterator_cf_opt(address_to_storage_cf, rocksdb_read_options());
    (
        // SAFETY: Both raw iterators were created from `db.db` (`rocks`).
        unsafe { SharedIterators::new(account_iterator, storage_iterator, db.db.arc()) },
        cache_view,
    )
}

pub struct StateDB {
    block_num: u64,
    /// `None` when the database is empty (no blocks committed yet).
    /// Stores full BlockInfo to preserve `other` fields (e.g. l1FeeRate).
    block_info: Option<Arc<BlockInfo>>,
    /// Shared iterators
    iterators: Arc<SharedIterators>,
    /// The state cache view the iterators read under; `None` reads bypass
    /// the cache.
    cache_view: Option<state_cache::ReadView>,
    /// Tracker ID for iterator lifecycle management
    tracker_id: Option<u64>,
    /// Shared timeout flag with IteratorTracker
    timed_out: Option<TimeoutFlag>,
    /// Schema v3: read options at `block_num` for timestamped lookups.
    udt: Option<udt::UdtReader>,
    /// Schema v3: read options at the cache view's head, for state cache
    /// probes; created on the first probe.
    udt_head: std::sync::OnceLock<udt::UdtReader>,
    /// Declared last, so dropped last: dropping the last reference closes
    /// the database, and the iterators above must be gone by then.
    db: Arc<DataBaseRef>,
}

impl Clone for StateDB {
    fn clone(&self) -> Self {
        let (iterators, cache_view) = new_state_iterators(&self.db, self.block_num);

        // Register cloned StateDB with iterator tracker if enabled
        let (tracker_id, timed_out) =
            if ITERATOR_TRACKER.is_enabled() && self.db.takes_version_ssts() {
                let id = next_statedb_id();
                let flag = ITERATOR_TRACKER.register(id, self.block_num, iterators.clone());
                (Some(id), Some(flag))
            } else {
                (None, None)
            };

        Self {
            db: self.db.clone(),
            block_num: self.block_num,
            block_info: self.block_info.clone(),
            iterators,
            cache_view,
            tracker_id,
            timed_out,
            udt: self.db.udt.then(|| udt::UdtReader::new(self.block_num)),
            udt_head: std::sync::OnceLock::new(),
        }
    }
}

impl Debug for StateDB {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateDB")
            .field("block_num", &self.block_num)
            .field("block_info", &self.block_info)
            .finish()
    }
}

unsafe impl Send for StateDB {}
unsafe impl Sync for StateDB {}

impl Drop for StateDB {
    fn drop(&mut self) {
        // Unregister from iterator tracker if we have a tracker_id
        if let Some(id) = self.tracker_id {
            ITERATOR_TRACKER.unregister(id);
        }
    }
}

impl StateDB {
    /// Check if this StateDB's iterator has timed out
    #[inline]
    fn check_timeout(&self) -> Result<(), Error> {
        if let Some(ref flag) = self.timed_out {
            if flag.load(Ordering::Relaxed) {
                return Err(Error::IteratorTimedOut(self.block_num));
            }
        }
        Ok(())
    }

    /// Schema v3: cache `span`, which a miss on `key` just read (it ends at
    /// the read block), after probing at the head if that can extend it.
    fn udt_record<const N: usize, V>(
        &self,
        view: &state_cache::ReadView,
        table: &Table<N, V>,
        cached: &Option<Arc<Entry<V>>>,
        col: StorageTypeColumn,
        key: [u8; N],
        mut span: Span<V>,
    ) -> Result<(), Error>
    where
        V: Copy + PartialEq + std::fmt::Debug + Send + Sync + 'static,
    {
        let mut newer = None;
        if counted_probe(StateCache::probe(cached, view, self.block_num, &span)) {
            let reader = self
                .udt_head
                .get_or_init(|| udt::UdtReader::new(view.head()));
            match reader.get(self.db.db.get(), col, &key)?.map(|f| f.block) {
                // The newest version at the head is above the read one, or
                // the key was written after the read block.
                Some(newest) if !span.found || newest > span.lo => {
                    STORAGE_METRICS.state_cache_probes_newer.increment(1);
                    newer = Some(newest);
                }
                _ => span.hi = view.head(),
            }
        }
        table.record_udt(key, span, newer);
        Ok(())
    }

    /// Read only cache misses in a batch, retaining the scalar path's span
    /// learning and head-probe policy. Account and storage reads share this.
    fn read_udt_many<const N: usize, V>(
        &self,
        reader: &udt::UdtReader,
        col: StorageTypeColumn,
        keys: &[[u8; N]],
        table: Option<&Table<N, V>>,
        decode: impl Fn(&[u8]) -> V,
    ) -> Result<Vec<V>, Error>
    where
        V: Copy + PartialEq + Debug + Send + Sync + 'static,
    {
        disable_perf_counters();
        self.check_timeout()?;
        let (hits, misses, latency) = match col {
            StorageTypeColumn::AddressToAccount => (
                &STORAGE_METRICS.account_cache_hits,
                &STORAGE_METRICS.account_cache_misses,
                &STORAGE_METRICS.read_account_many_latency,
            ),
            StorageTypeColumn::AddressToStorage => (
                &STORAGE_METRICS.storage_cache_hits,
                &STORAGE_METRICS.storage_cache_misses,
                &STORAGE_METRICS.read_storage_many_latency,
            ),
            _ => unreachable!("only account and storage CFs are timestamped"),
        };
        let cache = self.cache_view.as_ref().zip(table);
        let mut out = vec![decode(&[]); keys.len()];
        let mut pending = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            let mut cached = None;
            if let Some((_, table)) = cache {
                match table.lookup(key, self.block_num) {
                    Lookup::Hit(span) => {
                        hits.increment(1);
                        out[i] = span.value;
                        continue;
                    }
                    Lookup::Miss(entry) => {
                        misses.increment(1);
                        record_state_cache_miss(&entry, self.block_num);
                        cached = entry;
                    }
                }
            }
            if is_op_system_address(key[..32].try_into().unwrap()) {
                match col {
                    StorageTypeColumn::AddressToAccount => {
                        STORAGE_METRICS.archive_op_system_account_gets.increment(1);
                    }
                    StorageTypeColumn::AddressToStorage => {
                        STORAGE_METRICS.archive_op_system_storage_gets.increment(1);
                    }
                    _ => {}
                }
            }
            pending.push((i, cached));
        }
        if !pending.is_empty() {
            let raw_keys: Vec<&[u8]> = pending.iter().map(|(i, _)| keys[*i].as_slice()).collect();
            let start = std::time::Instant::now();
            let found = reader.get_many(self.db.db.get(), col, &raw_keys)?;
            latency.record(start.elapsed().as_secs_f64());
            for ((i, cached), found) in pending.into_iter().zip(found) {
                out[i] = decode(found.as_ref().map_or(&[], |f| f.value()));
                if let Some((view, table)) = cache {
                    let span = Span {
                        lo: found.as_ref().map_or(0, |f| f.block),
                        hi: self.block_num,
                        found: found.is_some(),
                        value: out[i],
                    };
                    self.udt_record(view, table, &cached, col, keys[i], span)?;
                }
            }
        }
        Ok(out)
    }

    /// Schema v4: read only cache misses in a batch through [`v4::Store::get_many`],
    /// recording the learned span of every missed key into `StateCache` without
    /// extra head probes.
    fn read_v4_many<const N: usize, V>(
        &self,
        store: &v4::Store,
        storage: bool,
        keys: &[[u8; N]],
        table: Option<&Table<N, V>>,
        default_val: V,
        decode: impl Fn(&v4::Read) -> Result<(V, Option<u64>), Error>,
    ) -> Result<Vec<V>, Error>
    where
        V: Copy + PartialEq + Debug + Send + Sync + 'static,
    {
        disable_perf_counters();
        self.check_timeout()?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let (hits, misses, found_cnt, missing_cnt, op_sys_cnt, latency) = if storage {
            (
                &STORAGE_METRICS.storage_cache_hits,
                &STORAGE_METRICS.storage_cache_misses,
                &STORAGE_METRICS.archive_storage_gets_found,
                &STORAGE_METRICS.archive_storage_gets_missing,
                &STORAGE_METRICS.archive_op_system_storage_gets,
                &STORAGE_METRICS.read_storage_many_latency,
            )
        } else {
            (
                &STORAGE_METRICS.account_cache_hits,
                &STORAGE_METRICS.account_cache_misses,
                &STORAGE_METRICS.archive_account_gets_found,
                &STORAGE_METRICS.archive_account_gets_missing,
                &STORAGE_METRICS.archive_op_system_account_gets,
                &STORAGE_METRICS.read_account_many_latency,
            )
        };
        let cache = self.cache_view.as_ref().zip(table);
        let mut out = vec![default_val; keys.len()];
        let mut pending: Vec<usize> = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            if let Some((_, table)) = cache {
                match table.lookup(key, self.block_num) {
                    Lookup::Hit(span) => {
                        hits.increment(1);
                        out[i] = span.value;
                        continue;
                    }
                    Lookup::Miss(entry) => {
                        misses.increment(1);
                        record_state_cache_miss(&entry, self.block_num);
                    }
                }
            }
            if is_op_system_address(key[..32].try_into().unwrap()) {
                op_sys_cnt.increment(1);
            }
            pending.push(i);
        }
        if !pending.is_empty() {
            let raw_keys: Vec<&[u8]> = pending.iter().map(|&i| keys[i].as_slice()).collect();
            let start = std::time::Instant::now();
            let reads = store.get_many(storage, &raw_keys, self.block_num)?;
            latency.record(start.elapsed().as_secs_f64());
            let mut found_n = 0u64;
            let mut missing_n = 0u64;
            for (i, read) in pending.into_iter().zip(reads) {
                let (val, version) = decode(&read)?;
                if version.is_some() {
                    found_n += 1;
                } else {
                    missing_n += 1;
                }
                out[i] = val;
                if let Some((view, table)) = cache {
                    let (span, ended) = v4_span(&read, version, val, view);
                    table.record(keys[i], span, ended);
                }
            }
            if found_n > 0 {
                found_cnt.increment(found_n);
            }
            if missing_n > 0 {
                missing_cnt.increment(missing_n);
            }
        }
        Ok(out)
    }
}

/// Record whether a state-cache miss was cold or warm (above/below/gap and volatile).
fn record_state_cache_miss<V>(entry: &Option<Arc<Entry<V>>>, block: u64) {
    match entry {
        None => STORAGE_METRICS.state_cache_cold_misses.increment(1),
        Some(entry) => {
            match entry.miss_reason(block) {
                MissReason::Above => STORAGE_METRICS.state_cache_warm_misses_above.increment(1),
                MissReason::Below => STORAGE_METRICS.state_cache_warm_misses_below.increment(1),
                MissReason::Gap => STORAGE_METRICS.state_cache_warm_misses_gap.increment(1),
            }
            if entry.is_volatile() {
                STORAGE_METRICS
                    .state_cache_warm_misses_volatile
                    .increment(1);
            }
        }
    }
}

/// Keccak256 hashes of fixed OP-stack system addresses whose archive reads are
/// counted for observability:
/// - `0x4200000000000000000000000000000000000015` (L1Block)
/// - `0x4200000000000000000000000000000000000019` (BaseFeeVault)
/// - `0x420000000000000000000000000000000000001A` (L1FeeVault)
/// - `0x420000000000000000000000000000000000001B` (OperatorFeeVault)
static OP_SYSTEM_ADDR_HASHES: LazyLock<[[u8; 32]; 4]> = LazyLock::new(|| {
    const ADDRS: [[u8; 20]; 4] = [
        [
            0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x15,
        ],
        [
            0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x19,
        ],
        [
            0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x1a,
        ],
        [
            0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x1b,
        ],
    ];
    ADDRS.map(|a| keccak256(a).0)
});

#[inline]
fn is_op_system_address(addr_hash: &[u8; 32]) -> bool {
    OP_SYSTEM_ADDR_HASHES.iter().any(|h| h == addr_hash)
}

/// Count a miss's probe decision; whether it probes.
fn counted_probe(probe: Probe) -> bool {
    match probe {
        Probe::Yes => {
            STORAGE_METRICS.state_cache_probes.increment(1);
            true
        }
        Probe::AtHead => {
            STORAGE_METRICS
                .state_cache_probes_skipped_at_head
                .increment(1);
            false
        }
        Probe::Capped => {
            STORAGE_METRICS
                .state_cache_probes_skipped_capped
                .increment(1);
            false
        }
        Probe::No => false,
    }
}

impl StateDB {
    /// [`StateDBRead::read_storage`] plus the block that wrote the value;
    /// `None` if no block did.
    pub fn read_storage_and_height(
        &self,
        address: H256,
        key: H256,
    ) -> Result<(U256, Option<u64>), Error> {
        disable_perf_counters();
        // Check timeout before using iterator
        self.check_timeout()?;
        let mut slot_key = [0u8; 64];
        slot_key[..32].copy_from_slice(address.as_slice());
        slot_key[32..].copy_from_slice(key.as_slice());
        let cache = self.cache_view.as_ref().zip(self.db.state_cache.as_ref());
        let mut cached = None;
        if let Some((_, cache)) = cache {
            match cache.storage.lookup(&slot_key, self.block_num) {
                Lookup::Hit(span) => {
                    STORAGE_METRICS.storage_cache_hits.increment(1);
                    return Ok((span.value, span.found.then_some(span.lo)));
                }
                Lookup::Miss(entry) => {
                    STORAGE_METRICS.storage_cache_misses.increment(1);
                    record_state_cache_miss(&entry, self.block_num);
                    cached = entry;
                }
            }
        }
        if is_op_system_address(&address.0) {
            STORAGE_METRICS.archive_op_system_storage_gets.increment(1);
        }

        if let Some(store) = &self.db.v4 {
            let start = std::time::Instant::now();
            let read = store.get(true, &slot_key, self.block_num)?;
            STORAGE_METRICS
                .read_storage_latency
                .record(start.elapsed().as_secs_f64());
            let (value, version) = match read.found {
                Some((block, v4::Val::Storage(value))) => {
                    STORAGE_METRICS.archive_storage_gets_found.increment(1);
                    (U256::from_be_bytes(value), Some(block))
                }
                None => {
                    STORAGE_METRICS.archive_storage_gets_missing.increment(1);
                    (U256::ZERO, None)
                }
                Some(_) => return Err(Error::ArchiveV4("account value under a slot".into())),
            };
            if let Some((view, cache)) = cache {
                let (span, ended) = v4_span(&read, version, value, view);
                cache.storage.record(slot_key, span, ended);
            }
            return Ok((value, version));
        }

        if let Some(reader) = &self.udt {
            let start = std::time::Instant::now();
            let found = reader.get(
                self.db.db.get(),
                StorageTypeColumn::AddressToStorage,
                &slot_key,
            )?;
            STORAGE_METRICS
                .read_storage_latency
                .record(start.elapsed().as_secs_f64());
            let (value, version) = found.map_or((U256::ZERO, None), |f| {
                (decode_storage(f.value()), Some(f.block))
            });
            if let Some((view, cache)) = cache {
                let span = Span {
                    lo: version.unwrap_or(0),
                    hi: self.block_num,
                    found: version.is_some(),
                    value,
                };
                self.udt_record(
                    view,
                    &cache.storage,
                    &cached,
                    StorageTypeColumn::AddressToStorage,
                    slot_key,
                    span,
                )?;
            }
            return Ok((value, version));
        }

        let start = std::time::Instant::now();
        let target_key = encode_storage_key(address, key, self.block_num);
        let mut storage_iter_guard = self.iterators.storage_iterator.lock().unwrap();
        let storage_iter = storage_iter_guard
            .as_mut()
            .ok_or(Error::IteratorTimedOut(self.block_num))?;
        // Inverted -> forward seek; legacy ascending -> seek_for_prev. See read_account.
        if inverted_block_encoding() {
            storage_iter.seek(target_key);
        } else {
            storage_iter.seek_for_prev(target_key);
        }
        STORAGE_METRICS
            .read_storage_latency
            .record(start.elapsed().as_secs_f64());
        let (value, version) = match storage_iter.key() {
            Some(raw_key_bytes) if raw_key_bytes[..64] == slot_key => {
                let version = decode_version_tail(&raw_key_bytes[64..96]);
                (decode_storage(storage_iter.value().unwrap()), Some(version))
            }
            Some(_) => (U256::ZERO, None),
            // An invalid iterator means no key at or after the target, unless
            // the seek failed: never report (or cache) an error as absence.
            None => {
                storage_iter.status()?;
                (U256::ZERO, None)
            }
        };

        if let Some((view, cache)) = cache {
            let mut span = Span {
                lo: version.unwrap_or(0),
                hi: self.block_num,
                found: version.is_some(),
                value,
            };
            let mut next_version_found = false;
            if version.is_some()
                && inverted_block_encoding()
                && counted_probe(StateCache::probe(&cached, view, self.block_num, &span))
            {
                (span.hi, next_version_found) =
                    newer_version_bound(storage_iter, &slot_key, self.block_num, view.head());
                if next_version_found {
                    STORAGE_METRICS.state_cache_probes_newer.increment(1);
                }
            }
            drop(storage_iter_guard);
            cache.storage.record(slot_key, span, next_version_found);
        }
        Ok((value, version))
    }

    /// The slots of `address` holding a non-zero value, with the value.
    fn storage_slots(&self, address: H256) -> Result<Vec<(H256, U256)>, Error> {
        let address_bytes: [u8; 32] = address.into();
        if self.udt.is_some() {
            return udt::storage_slots(self.db.db.get(), address_bytes, self.block_num);
        }
        if let Some(store) = &self.db.v4 {
            return Ok(store
                .storage_slots(&address_bytes, self.block_num)?
                .into_iter()
                .map(|(slot, value)| (H256::from(slot), U256::from_be_bytes(value)))
                .collect());
        }
        // Seeking to slots that may not exist: past the prefix bloom.
        let address_to_storage_cf = self
            .db
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let mut read_options = rocksdb_read_options();
        read_options.set_total_order_seek(true);
        let mut slot_iter = self
            .db
            .db
            .raw_iterator_cf_opt(address_to_storage_cf, read_options);
        let mut slots = Vec::new();
        let mut from = Some(U256::ZERO);
        while let Some(start) = from {
            // The newest version of the first slot at or after `start`: an
            // all-zero version tail sorts first under both encodings.
            let mut key = [0u8; STORAGE_KEY_LEN];
            key[..32].copy_from_slice(&address_bytes);
            key[32..64].copy_from_slice(&start.to_be_bytes::<32>());
            slot_iter.seek(key);
            let slot = match slot_iter.key() {
                Some(raw_key_bytes) if raw_key_bytes[..32] == address_bytes => {
                    H256::from_slice(&raw_key_bytes[32..64])
                }
                _ => break,
            };
            let value = self.read_storage(address, slot)?;
            if !value.is_zero() {
                slots.push((slot, value));
            }
            from = U256::from_be_bytes(slot.0).checked_add(U256::from(1));
        }
        Ok(slots)
    }
}

impl StateDBRead for StateDB {
    fn read_account(&self, address: H256) -> Result<Option<NewAccount>, Error> {
        disable_perf_counters();
        // Check timeout before using iterator
        self.check_timeout()?;
        let cache = self.cache_view.as_ref().zip(self.db.state_cache.as_ref());
        let mut cached = None;
        if let Some((_, cache)) = cache {
            match cache.accounts.lookup(&address.0, self.block_num) {
                Lookup::Hit(span) => {
                    STORAGE_METRICS.account_cache_hits.increment(1);
                    return Ok(span.value.map(|account| account.with_address(address)));
                }
                Lookup::Miss(entry) => {
                    STORAGE_METRICS.account_cache_misses.increment(1);
                    record_state_cache_miss(&entry, self.block_num);
                    cached = entry;
                }
            }
        }
        if is_op_system_address(&address.0) {
            STORAGE_METRICS.archive_op_system_account_gets.increment(1);
        }
        if let Some(store) = &self.db.v4 {
            let start = std::time::Instant::now();
            let read = store.get(false, address.as_slice(), self.block_num)?;
            STORAGE_METRICS
                .read_account_latency
                .record(start.elapsed().as_secs_f64());
            let (account, version) = match read.found {
                Some((
                    block,
                    v4::Val::Account {
                        nonce,
                        balance,
                        code_hash,
                    },
                )) => (
                    Some(CachedAccount {
                        balance: U256::from_be_bytes(balance),
                        nonce,
                        code_hash: H256::from(code_hash),
                    }),
                    Some(block),
                ),
                Some((block, v4::Val::Deleted)) => (None, Some(block)),
                None => (None, None),
                Some(_) => return Err(Error::ArchiveV4("slot value under an account".into())),
            };
            if version.is_some() {
                STORAGE_METRICS.archive_account_gets_found.increment(1);
            } else {
                STORAGE_METRICS.archive_account_gets_missing.increment(1);
            }
            if let Some((view, cache)) = cache {
                let (span, ended) = v4_span(&read, version, account, view);
                cache.accounts.record(address.0, span, ended);
            }
            return Ok(account.map(|account| account.with_address(address)));
        }
        if let Some(reader) = &self.udt {
            let start = std::time::Instant::now();
            let found = reader.get(
                self.db.db.get(),
                StorageTypeColumn::AddressToAccount,
                address.as_slice(),
            )?;
            STORAGE_METRICS
                .read_account_latency
                .record(start.elapsed().as_secs_f64());
            let version = found.as_ref().map(|f| f.block);
            let account = found.and_then(|f| decode_account(address, f.value()));
            if let Some((view, cache)) = cache {
                let span = Span {
                    lo: version.unwrap_or(0),
                    hi: self.block_num,
                    found: version.is_some(),
                    value: account.as_ref().map(CachedAccount::from),
                };
                self.udt_record(
                    view,
                    &cache.accounts,
                    &cached,
                    StorageTypeColumn::AddressToAccount,
                    address.0,
                    span,
                )?;
            }
            return Ok(account);
        }
        let mut account_iter_guard = self.iterators.account_iterator.lock().unwrap();
        let account_iter = account_iter_guard
            .as_mut()
            .ok_or(Error::IteratorTimedOut(self.block_num))?;
        let (account, version) = seek_account(account_iter, address, self.block_num)?;
        if let Some((view, cache)) = cache {
            let mut span = Span {
                lo: version.unwrap_or(0),
                hi: self.block_num,
                found: version.is_some(),
                value: account.as_ref().map(CachedAccount::from),
            };
            let mut next_version_found = false;
            // Probe under the same lock: another reader of this handle may
            // move the iterator once it is released.
            if version.is_some()
                && inverted_block_encoding()
                && counted_probe(StateCache::probe(&cached, view, self.block_num, &span))
            {
                (span.hi, next_version_found) = newer_version_bound(
                    account_iter,
                    address.as_slice(),
                    self.block_num,
                    view.head(),
                );
                if next_version_found {
                    STORAGE_METRICS.state_cache_probes_newer.increment(1);
                }
            }
            drop(account_iter_guard);
            cache.accounts.record(address.0, span, next_version_found);
        }
        Ok(account)
    }

    fn read_storage(&self, address: H256, key: H256) -> Result<U256, Error> {
        Ok(self.read_storage_and_height(address, key)?.0)
    }

    fn read_code(&self, code_hash: H256) -> Result<Option<Bytes>, Error> {
        self.db.read_code(code_hash)
    }

    fn read_code_for_analysis(&self, code_hash: H256) -> Result<Option<Bytes>, Error> {
        self.db.read_code_for_analysis(code_hash)
    }

    fn read_code_many(&self, code_hashes: &[H256]) -> Result<Vec<Option<Bytes>>, Error> {
        self.db.read_code_many(code_hashes)
    }

    fn read_code_many_for_analysis(
        &self,
        code_hashes: &[H256],
    ) -> Result<Vec<Option<Bytes>>, Error> {
        self.db.read_code_many_for_analysis(code_hashes)
    }

    fn mark_code_analyzed(&self, code_hash: H256) {
        self.db.mark_code_analyzed(code_hash);
    }

    fn cache_raw_code(&self, code_hash: H256, code: Bytes) {
        self.db.cache_raw_code(code_hash, code);
    }

    fn read_account_many(&self, addresses: &[H256]) -> Result<Vec<Option<NewAccount>>, Error> {
        if let Some(store) = &self.db.v4 {
            let keys: Vec<[u8; 32]> = addresses.iter().map(|address| address.0).collect();
            let accounts = self.read_v4_many(
                store,
                false,
                &keys,
                self.db.state_cache.as_ref().map(|cache| &cache.accounts),
                None,
                |read| match read.found {
                    Some((
                        block,
                        v4::Val::Account {
                            nonce,
                            balance,
                            code_hash,
                        },
                    )) => Ok((
                        Some(CachedAccount {
                            balance: U256::from_be_bytes(balance),
                            nonce,
                            code_hash: H256::from(code_hash),
                        }),
                        Some(block),
                    )),
                    Some((block, v4::Val::Deleted)) => Ok((None, Some(block))),
                    None => Ok((None, None)),
                    Some(_) => Err(Error::ArchiveV4("slot value under an account".into())),
                },
            )?;
            return Ok(addresses
                .iter()
                .zip(accounts)
                .map(|(address, account)| account.map(|account| account.with_address(*address)))
                .collect());
        }
        let Some(reader) = &self.udt else {
            return addresses
                .iter()
                .map(|address| self.read_account(*address))
                .collect();
        };
        let keys: Vec<_> = addresses.iter().map(|address| address.0).collect();
        let accounts = self.read_udt_many(
            reader,
            StorageTypeColumn::AddressToAccount,
            &keys,
            self.db.state_cache.as_ref().map(|cache| &cache.accounts),
            decode_cached_account,
        )?;
        Ok(addresses
            .iter()
            .zip(accounts)
            .map(|(address, account)| account.map(|account| account.with_address(*address)))
            .collect())
    }

    fn read_storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Error> {
        if let Some(store) = &self.db.v4 {
            let raw_keys: Vec<[u8; 64]> = keys
                .iter()
                .map(|(address, slot)| {
                    let mut key = [0; 64];
                    key[..32].copy_from_slice(address.as_slice());
                    key[32..].copy_from_slice(slot.as_slice());
                    key
                })
                .collect();
            return self.read_v4_many(
                store,
                true,
                &raw_keys,
                self.db.state_cache.as_ref().map(|cache| &cache.storage),
                U256::ZERO,
                |read| match read.found {
                    Some((block, v4::Val::Storage(value))) => {
                        Ok((U256::from_be_bytes(value), Some(block)))
                    }
                    None => Ok((U256::ZERO, None)),
                    Some(_) => Err(Error::ArchiveV4("account value under a slot".into())),
                },
            );
        }
        let Some(reader) = &self.udt else {
            return keys
                .iter()
                .map(|(address, key)| self.read_storage(*address, *key))
                .collect();
        };
        let keys: Vec<[u8; 64]> = keys
            .iter()
            .map(|(address, slot)| {
                let mut key = [0; 64];
                key[..32].copy_from_slice(address.as_slice());
                key[32..].copy_from_slice(slot.as_slice());
                key
            })
            .collect();
        self.read_udt_many(
            reader,
            StorageTypeColumn::AddressToStorage,
            &keys,
            self.db.state_cache.as_ref().map(|cache| &cache.storage),
            decode_storage,
        )
    }

    // Schema v4 supports native page-grouped and parallel batched reads across
    // accounts, storage, and code (`Store::get_many` / `Store::code_many`),
    // enabling RPC multicall prefetch while keeping legacy RocksDB archive
    // schemas conservative.
    fn supports_batched_reads(&self) -> bool {
        self.db.v4.is_some()
    }

    fn read_block_hash(&self, block_num: u64) -> Result<H256, Error> {
        if let Some(info) = &self.block_info {
            if block_num == self.block_num {
                return Ok(info.header.hash);
            }
        }
        self.db.read_block_hash(block_num)
    }

    fn read_block_info(&self, block_hash: H256) -> Result<Option<BlockInfo>, Error> {
        Ok(self
            .read_block_info_arc(block_hash)?
            .map(|info| info.as_ref().clone()))
    }

    fn read_block_info_arc(&self, block_hash: H256) -> Result<Option<Arc<BlockInfo>>, Error> {
        if let Some(info) = &self.block_info {
            if block_hash == info.header.hash {
                return Ok(Some(Arc::clone(info)));
            }
        }
        self.db.read_block_info_arc(block_hash)
    }
    fn read_latest_block_hash(&self) -> Result<H256, Error> {
        match &self.block_info {
            Some(info) => Ok(info.header.hash),
            None => self.db.read_latest_block_hash(),
        }
    }

    fn read_storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, Error> {
        self.storage_slots(address).map(Some)
    }
}
/// StateDB delegates all write operations to Arc<DataBaseRef>
impl StateDBWrite for StateDB {
    type DBWriteBatch = ArchiveRocksDBWriteBatch;

    fn prepare_write_batch(&self) -> Result<Self::DBWriteBatch, Error> {
        self.db.prepare_write_batch()
    }

    fn write_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_num: u64,
        block_hash: H256,
    ) -> Result<(), Error> {
        self.db.write_block_hash(batch, block_num, block_hash)
    }

    fn write_block_info(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_info: BlockInfo,
    ) -> Result<(), Error> {
        self.db.write_block_info(batch, block_info)
    }

    fn write_account(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        block_num: u64,
        raw_account: Option<NewAccount>,
    ) -> Result<(), Error> {
        self.db
            .write_account(batch, address, block_num, raw_account)
    }

    fn write_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        key: H256,
        block_num: u64,
        value: U256,
    ) -> Result<(), Error> {
        self.db.write_storage(batch, address, key, block_num, value)
    }

    /// The archive keeps every version of a slot, so the storage an account
    /// held stays readable past its deletion unless zeroed here.
    fn clear_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        block_num: u64,
    ) -> Result<(), Error> {
        for (slot, _) in self.storage_slots(address)? {
            self.db
                .write_storage(batch, address, slot, block_num, U256::ZERO)?;
        }
        Ok(())
    }

    fn write_code(
        &self,
        batch: &mut Self::DBWriteBatch,
        code_hash: H256,
        code: Bytes,
    ) -> Result<(), Error> {
        self.db.write_code(batch, code_hash, code)
    }

    fn write_latest_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_hash: H256,
    ) -> Result<(), Error> {
        self.db.write_latest_block_hash(batch, block_hash)
    }

    fn commit(&self, batch: Self::DBWriteBatch) -> Result<(), Error> {
        self.db.commit(batch)
    }
}

/// Direct write implementation for `Arc<DataBaseRef>` without needing a StateDB instance.
/// This is useful for bulk initialization where we don't need read capabilities.
impl StateDBWrite for Arc<DataBaseRef> {
    type DBWriteBatch = ArchiveRocksDBWriteBatch;

    fn prepare_write_batch(&self) -> Result<Self::DBWriteBatch, Error> {
        Ok(ArchiveRocksDBWriteBatch::new())
    }

    fn write_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_num: u64,
        block_hash: H256,
    ) -> Result<(), Error> {
        if self.v4.is_some() {
            batch.note_block(block_num);
            batch.v4_hashes.push((block_num, block_hash));
            return Ok(());
        }
        let block_num_to_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        let block_hash_bytes: [u8; 32] = block_hash.into();
        let block_num_bytes = encode_block_num(block_num);
        batch.note_block(block_num);
        batch.inner.put_cf(
            block_num_to_block_hash_cf,
            block_num_bytes,
            block_hash_bytes,
        );
        Ok(())
    }

    fn write_block_info(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_info: BlockInfo,
    ) -> Result<(), Error> {
        let block_hash_bytes: [u8; 32] = block_info.header.hash.into();
        let mut block_info_bytes = Vec::new();
        let block_header: RawHeader = block_info.header.inner.clone();
        block_header.encode(&mut block_info_bytes);
        if !block_info.other.is_empty() {
            let other_bytes = serde_json::to_vec(&block_info.other).map_err(|e| {
                Error::UnSupported(format!("Failed to serialize other fields: {}", e))
            })?;
            block_info_bytes.extend_from_slice(&other_bytes);
        }
        let hash = block_info.header.hash;
        let number = block_info.header.number;
        if self.v4.is_some() {
            batch.block_infos.push(block_index::entry(&hash, number)?);
            batch.v4_infos.push((number, hash, block_info_bytes));
            return Ok(());
        }
        if self.block_index.is_some() {
            let cf = self
                .db
                .cf_handle(StorageTypeColumn::BlockNumToBlockInfo.to_str())
                .unwrap();
            batch.block_infos.push(block_index::entry(&hash, number)?);
            batch.inner.put_cf(
                cf,
                block_index::key(number),
                block_index::record(hash, &block_info_bytes),
            );
        } else {
            let cf = self
                .db
                .cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
                .unwrap();
            batch.inner.put_cf(cf, block_hash_bytes, block_info_bytes);
        }
        Ok(())
    }

    fn write_account(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        block_num: u64,
        raw_account: Option<NewAccount>,
    ) -> Result<(), Error> {
        let account_key = encode_account_key(address, block_num);
        let value = raw_account.map(encode_slim_account).unwrap_or_default();
        batch.note_block(block_num);
        batch.account_writes.push((account_key, value));
        Ok(())
    }

    fn write_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        key: H256,
        block_num: u64,
        value: U256,
    ) -> Result<(), Error> {
        let storage_key = encode_storage_key(address, key, block_num);
        let value_bytes: [u8; 32] = value.to_be_bytes();

        batch.note_block(block_num);
        batch.storage_writes.push((storage_key, value_bytes));
        Ok(())
    }

    fn write_code(
        &self,
        batch: &mut Self::DBWriteBatch,
        code_hash: H256,
        code: Bytes,
    ) -> Result<(), Error> {
        if self.v4.is_some() {
            batch.v4_codes.push((code_hash, code));
            return Ok(());
        }
        let address_to_code_cf = self
            .db
            .cf_handle(StorageTypeColumn::HashToCode.to_str())
            .unwrap();
        let code_hash_bytes = code_hash.as_slice();
        batch
            .inner
            .put_cf(address_to_code_cf, code_hash_bytes, code);
        Ok(())
    }

    fn write_latest_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_hash: H256,
    ) -> Result<(), Error> {
        if self.v4.is_some() {
            batch.v4_head = Some(block_hash);
            return Ok(());
        }
        let latest_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
            .unwrap();
        batch
            .inner
            .put_cf(latest_block_hash_cf, [1u8], block_hash.as_slice());
        Ok(())
    }

    fn commit(&self, mut batch: Self::DBWriteBatch) -> Result<(), Error> {
        if let Some(store) = &self.v4 {
            return self.v4_commit(store, batch);
        }
        if !batch.account_writes.is_empty() {
            let address_to_account_cf = self
                .db
                .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
                .unwrap();
            // Stable sort by key: equal keys keep insertion order, so the last
            // write per key is naturally the last entry within its run.
            batch.account_writes.sort_by(|a, b| a.0.cmp(&b.0));

            let mut last_write: Option<([u8; 64], Vec<u8>)> = None;
            for (key, value) in batch.account_writes {
                if let Some((prev_key, prev_value)) = last_write.take() {
                    if prev_key != key {
                        put_account_version(
                            &mut batch.inner,
                            address_to_account_cf,
                            &prev_key,
                            &prev_value,
                            self.udt,
                        );
                    }
                }
                last_write = Some((key, value));
            }
            if let Some((key, value)) = last_write {
                put_account_version(
                    &mut batch.inner,
                    address_to_account_cf,
                    &key,
                    &value,
                    self.udt,
                );
            }
        }

        if !batch.storage_writes.is_empty() {
            let address_to_storage_cf = self
                .db
                .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
                .unwrap();
            // Stable sort by key: equal keys keep insertion order, so the last
            // write per key is naturally the last entry within its run.
            batch.storage_writes.sort_by(|a, b| a.0.cmp(&b.0));

            let mut last_write: Option<([u8; 96], [u8; 32])> = None;
            for (key, value) in batch.storage_writes {
                if let Some((prev_key, prev_value)) = last_write.take() {
                    if prev_key != key {
                        put_storage_version(
                            &mut batch.inner,
                            address_to_storage_cf,
                            &prev_key,
                            &prev_value,
                            self.udt,
                        );
                    }
                }
                last_write = Some((key, value));
            }
            if let Some((key, value)) = last_write {
                put_storage_version(
                    &mut batch.inner,
                    address_to_storage_cf,
                    &key,
                    &value,
                    self.udt,
                );
            }
        }

        // Indexed before the write: a reader that sees the block must find it.
        if let Some(index) = &self.block_index {
            index.note(&batch.block_infos)?;
        }
        let mut wo = WriteOptions::default();
        wo.set_sync(batch.sync);
        self.db.write_opt(batch.inner, &wo)?;
        if let Some(index) = &self.block_index {
            index.committed();
        }
        if let (Some(cache), Some(max)) = (&self.state_cache, batch.max_block) {
            cache.advance_head(max);
        }
        Ok(())
    }
}

impl DataBaseRef {
    /// Schema v4: put the batch into the store's memtable: the account and
    /// storage versions, the block infos and the new code. Nothing of it is
    /// in a file until the memtable is flushed; a process that stops before
    /// that opens at the last flushed block, and the node fetches the later
    /// ones again.
    fn v4_commit(
        &self,
        store: &v4::Store,
        mut batch: ArchiveRocksDBWriteBatch,
    ) -> Result<(), Error> {
        type Versions = (Vec<([u8; 32], v4::Val)>, Vec<([u8; 64], [u8; 32])>);
        let mut blocks: std::collections::BTreeMap<u64, Versions> = Default::default();
        // Stable sorts: among equal keys the last write stays last and wins.
        let mut accounts = std::mem::take(&mut batch.account_writes);
        accounts.sort_by(|a, b| a.0.cmp(&b.0));
        for (i, (key, value)) in accounts.iter().enumerate() {
            if accounts.get(i + 1).is_some_and(|next| next.0 == *key) {
                continue;
            }
            let val = match decode_cached_account(value) {
                Some(account) => v4::Val::Account {
                    nonce: account.nonce,
                    balance: account.balance.to_be_bytes(),
                    code_hash: account.code_hash.0,
                },
                None => v4::Val::Deleted,
            };
            let address: [u8; 32] = key[..32].try_into().unwrap();
            let block = decode_version_tail(&key[32..]);
            blocks.entry(block).or_default().0.push((address, val));
        }
        let mut slots = std::mem::take(&mut batch.storage_writes);
        slots.sort_by(|a, b| a.0.cmp(&b.0));
        for (i, (key, value)) in slots.iter().enumerate() {
            if slots.get(i + 1).is_some_and(|next| next.0 == *key) {
                continue;
            }
            let slot: [u8; 64] = key[..64].try_into().unwrap();
            let block = decode_version_tail(&key[64..]);
            blocks.entry(block).or_default().1.push((slot, *value));
        }
        // A block the batch only names moves the head.
        if let Some(max) = batch.max_block {
            blocks.entry(max).or_default();
        }
        // A block's hash and its info are written apart; one without an
        // info keeps its hash.
        let mut infos: std::collections::BTreeMap<u64, (H256, Vec<u8>)> = batch
            .v4_hashes
            .iter()
            .map(|(number, hash)| (*number, (*hash, Vec::new())))
            .collect();
        for (number, hash, info) in std::mem::take(&mut batch.v4_infos) {
            if infos.get(&number).is_some_and(|held| held.0 != hash) {
                return Err(Error::UnSupported(format!(
                    "block {number} is written with two hashes"
                )));
            }
            infos.insert(number, (hash, info));
        }
        // The head is the last block written and cannot be anything else.
        if let Some(head) = batch.v4_head {
            let top = infos
                .keys()
                .next_back()
                .copied()
                .max(blocks.keys().next_back().copied())
                .max(store.head());
            let hash = match top {
                Some(top) => match infos.get(&top) {
                    Some(info) => Some(info.0),
                    None => store.block_hash(top)?.map(H256::from),
                },
                None => None,
            };
            if hash != Some(head) {
                return Err(Error::UnSupported(format!(
                    "the head of a schema v4 archive is the last block written ({top:?}): \
                     it cannot be moved to {head}"
                )));
            }
        }
        let versions: Vec<v4::BlockVersions> = blocks
            .iter()
            .map(|(block, (accounts, slots))| (*block, accounts.as_slice(), slots.as_slice()))
            .collect();
        let infos: Vec<(u64, v4::BlockRec)> = infos
            .into_iter()
            .map(|(number, (hash, info))| (number, (hash.0, Arc::from(info))))
            .collect();
        let codes: Vec<([u8; 32], Arc<[u8]>)> = batch
            .v4_codes
            .iter()
            .map(|(hash, code)| (hash.0, Arc::from(&code[..])))
            .collect();
        // Indexed before the write: a reader that sees the block must find it.
        if let Some(index) = &self.block_index {
            index.note(&batch.block_infos)?;
        }
        store.commit(&versions, &infos, &codes)?;
        if let Some(index) = &self.block_index {
            index.committed();
        }
        if let (Some(cache), Some(max)) = (&self.state_cache, batch.max_block) {
            cache.advance_head(max);
        }
        store.flush_if_due()
    }
}

fn put_account_version(
    batch: &mut WriteBatch,
    cf: &ColumnFamily,
    key: &[u8; 64],
    value: &[u8],
    udt: bool,
) {
    if udt {
        let ts = udt::encode_ts(decode_version_tail(&key[32..]));
        batch.put_cf_with_ts(cf, &key[..32], ts, value);
    } else {
        batch.put_cf(cf, key, value);
    }
}

/// Write one storage version; see [`put_account_version`]. Schema v3 also
/// strips the value's leading zeros.
#[inline]
fn put_storage_version(
    batch: &mut WriteBatch,
    cf: &ColumnFamily,
    key: &[u8; 96],
    value: &[u8; 32],
    udt: bool,
) {
    if udt {
        let ts = udt::encode_ts(decode_version_tail(&key[64..]));
        batch.put_cf_with_ts(cf, &key[..64], ts, udt::strip_leading_zeros(value));
    } else {
        batch.put_cf(cf, key, value);
    }
}

/// Serializes tests that call [`DataBaseRef::open`], since archive tests share
/// process-global block-height key encoding flags (`set_inverted_block_encoding`).
/// Every test that opens an archive DB must hold this lock for its duration.
#[cfg(test)]
pub(crate) static ARCHIVE_DB_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::serde::OtherFields;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn archive_header_optional_fields_roundtrip() {
        for value in [0, 0x7f, 0x80, u64::MAX] {
            for withdrawals in [false, true] {
                for fields in 0..=7 {
                    let header = RawHeader {
                        number: 42,
                        base_fee_per_gas: (fields >= 1).then_some(value),
                        withdrawals_root: withdrawals.then_some(H256::repeat_byte(1)),
                        blob_gas_used: (fields >= 2).then_some(value),
                        excess_blob_gas: (fields >= 3).then_some(value),
                        parent_beacon_block_root: (fields >= 4).then_some(H256::repeat_byte(2)),
                        requests_hash: (fields >= 5).then_some(H256::repeat_byte(3)),
                        block_access_list_hash: (fields >= 6).then_some(H256::repeat_byte(4)),
                        slot_number: (fields >= 7).then_some(value),
                        ..Default::default()
                    };
                    let mut bytes = Vec::new();
                    header.encode(&mut bytes);
                    let other = br#"{"chainField":"preserved"}"#;
                    bytes.extend_from_slice(other);
                    let mut buf = bytes.as_slice();
                    assert_eq!(decode_archive_header(&mut buf).unwrap(), header);
                    assert_eq!(buf, other);
                    let decoded = decode_block_info(H256::ZERO, &bytes).unwrap();
                    assert_eq!(decoded.header.inner, header);
                    assert_eq!(decoded.other.get("chainField"), Some(&json!("preserved")));
                }
            }
        }
    }

    #[test]
    fn archive_header_real_blocks_roundtrip() {
        // Real NodeX S3 genesis and official RPC headers cited in PR #371.
        for (json, number, fee) in [
            (
                include_str!("testdata/apertum-genesis.json"),
                0,
                25_000_000_000,
            ),
            (
                include_str!("testdata/apertum-13496858.json"),
                13_496_858,
                25_000_000_000,
            ),
            (
                include_str!("testdata/avax-103327126.json"),
                103_327_126,
                7_500_000_000,
            ),
        ] {
            let original: BlockInfo = serde_json::from_str(json).unwrap();
            assert_eq!(original.header.inner.number, number);
            assert_eq!(original.header.inner.base_fee_per_gas, Some(fee));
            assert_eq!(original.header.inner.withdrawals_root, None);
            let bytes = encode_block_info(&original);
            let decoded = decode_block_info(original.header.hash, &bytes).unwrap();
            assert_eq!(
                decoded.header.inner, original.header.inner,
                "block {number}"
            );
            assert_eq!(decoded.other, original.other, "block {number}");
            eprintln!(
                "block {number}: baseFee {fee} -> {:?}; header and OtherFields match",
                decoded.header.inner.base_fee_per_gas
            );
        }
    }

    #[test]
    fn archive_header_rejects_truncated_payload() {
        let header = RawHeader {
            base_fee_per_gas: Some(25_000_000_000),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        header.encode(&mut bytes);
        bytes.pop();
        assert!(decode_archive_header(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn test_balanced_split_keys() {
        let file = |k: u8, size| (vec![k], size);
        // One big file between small ones gets a range of its own.
        let files = vec![
            file(5, 10),
            file(1, 10),
            file(3, 100),
            file(7, 10),
            file(9, 10),
        ];
        assert_eq!(balanced_split_keys(files, 4), vec![vec![3], vec![5]]);
        // Even sizes split evenly; one range means no split.
        let even: Vec<_> = (0..8).map(|k| file(k, 10)).collect();
        assert_eq!(
            balanced_split_keys(even.clone(), 4),
            vec![vec![2], vec![4], vec![6]]
        );
        assert!(balanced_split_keys(even, 1).is_empty());
        // Files that start on the same key (a v3 key's versions) give one split.
        let same = vec![file(1, 10), file(2, 10), file(2, 10), file(3, 10)];
        assert_eq!(balanced_split_keys(same, 4), vec![vec![2], vec![3]]);
        assert!(balanced_split_keys(Vec::new(), 4).is_empty());
    }

    fn make_block_info_with_other() -> BlockInfo {
        let block_json = json!({
            "hash":"0x321040cad932841b60186b937dd7b05a9a19a7b5a4d9f34e6f824f3b98346c5c",
            "parentHash":"0xcc4374d84f296ed5b45631fdafc7b788ea6070080c8d2a39447229af5fe779b5",
            "sha3Uncles":"0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347",
            "miner":"0x3100000000000000000000000000000000000005",
            "stateRoot":"0x8c0c93b3d3e3fbc8f39151adf14d6beee4cf1b2268f6ed0da6043ad3c8505cff",
            "transactionsRoot":"0xad8a61086a9fb2b79c10e248dcedef3d2d07082e518ca04ab966d4b5e6df6684",
            "receiptsRoot":"0xd7382684c788e295ee56dfd7fc0503becf28766585400cee47ce3eb1b790e4d8",
            "logsBloom":"0x00000000000000000000000000000000000000000000000000400000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000800000000000080000000000000000000000000000000000400000000000008400000000000000000002000000000000000400000000000140000000000000002000000000000000000000000040000000010000000002000000000004000000000000000000000000000000000000000000000400000000000000000000000000080000000000000000000000000000000000440000000000000000000000000000000020000000000000000000000000000000000000000",
            "difficulty":"0x0",
            "number":"0x1",
            "gasLimit":"0x989680",
            "gasUsed":"0x5a444",
            "timestamp":"0x692608fb",
            "extraData":"0x",
            "mixHash":"0x0000000000000000000000000000000000000000000000000000000000000000",
            "nonce":"0x0000000000000000",
            "baseFeePerGas":"0x342770c0",
            "withdrawalsRoot":"0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421",
            "blobGasUsed":"0x0",
            "excessBlobGas":"0x0",
            "parentBeaconBlockRoot":"0x0000000000000000000000000000000000000000000000000000000000000000",
            "requestsHash":"0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            "l1FeeRate":"0xdf847580"
        });
        serde_json::from_value::<BlockInfo>(block_json).unwrap()
    }

    /// Simulate the write_block_info encoding: RLP(RawHeader) + JSON(other)
    fn encode_block_info(block_info: &BlockInfo) -> Vec<u8> {
        let mut bytes = Vec::new();
        let raw_header: RawHeader = block_info.header.inner.clone();
        raw_header.encode(&mut bytes);
        if !block_info.other.is_empty() {
            let other_bytes = serde_json::to_vec(&block_info.other).unwrap();
            bytes.extend_from_slice(&other_bytes);
        }
        bytes
    }

    /// Simulate the read_block_info decoding: RLP decode + JSON other
    fn decode_block_info_bytes(
        block_hash: H256,
        data: &[u8],
    ) -> Result<BlockInfo, Box<dyn std::error::Error>> {
        let buf = &mut &data[..];
        let block_header = RawHeader::decode(buf)?;
        let other: OtherFields = if buf.is_empty() {
            Default::default()
        } else {
            serde_json::from_slice(buf).unwrap_or_default()
        };
        let block = Block {
            header: Header {
                hash: block_hash,
                inner: block_header,
                ..Default::default()
            },
            ..Default::default()
        };
        Ok(BlockInfo {
            inner: block,
            other,
        })
    }

    #[test]
    fn test_archive_block_info_roundtrip_preserves_other_fields() {
        let original = make_block_info_with_other();

        assert!(
            !original.other.is_empty(),
            "test data should have other fields"
        );
        assert!(
            original.other.get("l1FeeRate").is_some(),
            "test data should have l1FeeRate"
        );

        let encoded = encode_block_info(&original);
        let decoded =
            decode_block_info_bytes(original.header.hash, &encoded).expect("decode should succeed");

        assert_eq!(decoded.header.inner.number, original.header.inner.number);
        assert_eq!(
            decoded.header.inner.base_fee_per_gas,
            original.header.inner.base_fee_per_gas
        );
        assert_eq!(
            decoded.header.inner.requests_hash,
            original.header.inner.requests_hash
        );

        assert!(
            !decoded.other.is_empty(),
            "decoded block should preserve other fields"
        );
        assert_eq!(
            decoded.other.get("l1FeeRate"),
            original.other.get("l1FeeRate"),
            "l1FeeRate should survive roundtrip"
        );
    }

    #[test]
    fn test_archive_block_info_roundtrip_without_other_fields() {
        let block = Block {
            header: Header {
                hash: H256::ZERO,
                inner: RawHeader {
                    number: 42,
                    gas_limit: 10_000_000,
                    base_fee_per_gas: Some(1_000_000_000),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let original = BlockInfo::new(block);
        assert!(original.other.is_empty());

        let encoded = encode_block_info(&original);
        let decoded = decode_block_info_bytes(H256::ZERO, &encoded).expect("decode should succeed");

        assert_eq!(decoded.header.inner.number, 42);
        assert_eq!(decoded.header.inner.gas_limit, 10_000_000);
        assert!(decoded.other.is_empty());
    }

    #[test]
    fn test_cached_block_info_preserves_other_fields() {
        let original = make_block_info_with_other();
        let cached = Some(original.clone());

        let block_hash = original.header.hash;
        let result = cached
            .as_ref()
            .filter(|info| info.header.hash == block_hash)
            .cloned();

        assert!(result.is_some());
        let result = result.unwrap();
        assert_eq!(
            result.other.get("l1FeeRate"),
            original.other.get("l1FeeRate"),
            "cached block_info should preserve l1FeeRate"
        );
    }

    #[test]
    fn test_block_info_iter_decode_preserves_other_fields() {
        let original = make_block_info_with_other();
        let encoded = encode_block_info(&original);

        let buf = &mut encoded.as_slice();
        let block_header: RawHeader = RawHeader::decode(buf).unwrap();
        let other: OtherFields = if buf.is_empty() {
            Default::default()
        } else {
            serde_json::from_slice(buf).unwrap_or_default()
        };
        let block = Block {
            header: Header {
                hash: original.header.hash,
                inner: block_header,
                ..Default::default()
            },
            ..Default::default()
        };
        let decoded = BlockInfo {
            inner: block,
            other,
        };

        assert_eq!(
            decoded.other.get("l1FeeRate"),
            original.other.get("l1FeeRate"),
            "iter decode should preserve l1FeeRate"
        );
    }

    #[test]
    fn test_multiple_other_fields_roundtrip() {
        let block = Block {
            header: Header {
                hash: H256::ZERO,
                inner: RawHeader {
                    number: 100,
                    base_fee_per_gas: Some(875_000_000),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let mut other_map = BTreeMap::new();
        other_map.insert(
            "l1FeeRate".to_string(),
            serde_json::Value::String("0xdf847580".to_string()),
        );
        other_map.insert(
            "customField".to_string(),
            serde_json::Value::String("0xdeadbeef".to_string()),
        );
        let original = BlockInfo {
            inner: block,
            other: serde_json::from_value(serde_json::to_value(&other_map).unwrap()).unwrap(),
        };

        let encoded = encode_block_info(&original);
        let decoded = decode_block_info_bytes(H256::ZERO, &encoded).expect("decode should succeed");

        assert_eq!(
            decoded.other.get("l1FeeRate"),
            original.other.get("l1FeeRate")
        );
        assert_eq!(
            decoded.other.get("customField"),
            original.other.get("customField")
        );
    }

    /// Exclusive two-tier bytecode caching:
    /// 1. `eth_getCode` (`raw_code_by_hash`) caches `CachedCode::Raw(bytes)` in
    ///    `db.code_cache` without inserting into `REVM_CODE_CACHE`.
    /// 2. Subsequent EVM execution (`code_by_hash`) consumes the warm raw cache
    ///    entry directly from memory (verified by deleting the CF row beforehand!)
    ///    and replaces `Raw` with a 32-byte `CachedCode::AnalyzedRef` marker.
    /// 3. Repeat `db.read_code` / `read_code_many` serves `original_bytes()`
    ///    in O(1) via `AnalyzedRef -> get_analyzed_raw_code` with zero payload
    ///    duplication (`raw_cache.weight() == 32`).
    /// 4. An independent second database `db2` that never stored `code_hash`
    ///    returns `None` on `db2.read_code` / `db2.read_code_many` (no cross-DB
    ///    membership leak from the process-wide `REVM_CODE_CACHE`).
    /// 5. Concurrent raw readers and EVM promoters never leave `CachedCode::Raw`
    ///    co-resident with `REVM_CODE_CACHE`.
    #[test]
    fn test_exclusive_bytecode_cache_avoids_duplication() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct EnvGuard(Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("ARCHIVE_CODE_CACHE_MB", v),
                    None => std::env::remove_var("ARCHIVE_CODE_CACHE_MB"),
                }
            }
        }
        let _env = EnvGuard(std::env::var("ARCHIVE_CODE_CACHE_MB").ok());
        std::env::set_var("ARCHIVE_CODE_CACHE_MB", "64");

        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-exclusive-code-cache-test-{}",
            std::process::id()
        ));
        let dir2 = std::env::temp_dir().join(format!(
            "leafage-archive-exclusive-code-cache-other-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let db2 = Arc::new(DataBaseRef::open(&dir2, 64, false, false));

            // Unique bytecode not shared with any other test in this process.
            let code = Bytes::from(vec![
                0x60u8, 0x04, 0x56, 0xfe, 0x5b, 0x00, 0xca, 0xfe, 0xba, 0xbe, 0x12, 0x34,
            ]);
            let code_hash: H256 = alloy::primitives::keccak256(&code).0.into();
            let mut batch = db.prepare_write_batch().unwrap();
            db.write_code(&mut batch, code_hash, code.clone()).unwrap();
            db.commit(batch).unwrap();

            let state = db
                .db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            let wrapped = crate::db::StateDBWrapper(state);

            // (1) Raw code read fills `db.code_cache` with `CachedCode::Raw` without polluting `REVM_CODE_CACHE`.
            let raw = crate::interface::StateDB::<crate::interface::RevmState>::raw_code_by_hash(
                &wrapped, code_hash,
            )
            .unwrap();
            assert_eq!(raw, code);
            let raw_cache = db.code_cache.as_ref().expect("archive code cache enabled");
            assert_eq!(raw_cache.len(), 1);
            assert_eq!(
                raw_cache.peek(&code_hash),
                Some(CachedCode::Raw(code.clone()))
            );
            assert_eq!(
                raw_cache.weight(),
                (code.len() + std::mem::size_of::<H256>()) as u64
            );
            assert!(!crate::db::has_analyzed_code(&code_hash));

            // Delete the backing HashToCode CF row BEFORE EVM promotion: promotion must
            // consume the warm `CachedCode::Raw` entry from memory with zero disk reads!
            let cf = db
                .db
                .cf_handle(StorageTypeColumn::HashToCode.to_str())
                .unwrap();
            let code_hash_bytes: [u8; 32] = code_hash.into();
            db.db.delete_cf(cf, code_hash_bytes).unwrap();
            assert!(db.read_code_uncached(code_hash).unwrap().is_none());

            // (2) EVM load promotes from `CachedCode::Raw` into `REVM_CODE_CACHE` and
            // downgrades `db.code_cache` entry to a lightweight `AnalyzedRef` marker.
            let analyzed = crate::interface::StateDB::<crate::interface::RevmState>::code_by_hash(
                &wrapped, code_hash,
            )
            .unwrap();
            assert_eq!(analyzed.original_bytes(), code);
            if *crate::db::ANALYZED_CODE_CACHE_BYTES != 0 {
                assert_eq!(
                    crate::db::get_analyzed_raw_code(&code_hash),
                    Some(code.clone())
                );
                assert_eq!(raw_cache.peek(&code_hash), Some(CachedCode::AnalyzedRef));
                assert_eq!(raw_cache.weight(), ANALYZED_REF_WEIGHT_BYTES as u64);
            }

            // (3) Repeat `db.read_code` / `read_code_many` serves via `AnalyzedRef`
            // without re-inserting `CachedCode::Raw`.
            assert_eq!(db.read_code(code_hash).unwrap(), Some(code.clone()));
            assert_eq!(
                db.read_code_many(&[code_hash, code_hash]).unwrap(),
                vec![Some(code.clone()), Some(code.clone())]
            );
            if *crate::db::ANALYZED_CODE_CACHE_BYTES != 0 {
                assert_eq!(raw_cache.peek(&code_hash), Some(CachedCode::AnalyzedRef));
                assert_eq!(raw_cache.weight(), ANALYZED_REF_WEIGHT_BYTES as u64);
            }

            // (4) Second database `db2` must NOT leak `code_hash` from global `REVM_CODE_CACHE`.
            assert_eq!(db2.read_code(code_hash).unwrap(), None);
            assert_eq!(
                db2.read_code_many(&[code_hash, code_hash]).unwrap(),
                vec![None, None]
            );

            // (5) Concurrent raw read vs EVM promotion race never leaves `CachedCode::Raw`
            // co-resident once `REVM_CODE_CACHE` holds the contract.
            if *crate::db::ANALYZED_CODE_CACHE_BYTES != 0 {
                for round in 0..16u8 {
                    let race_code = Bytes::from(vec![
                        0x60u8,
                        0x04,
                        0x56,
                        0xfe,
                        0x5b,
                        0x00,
                        0xd0,
                        0x0d,
                        round,
                    ]);
                    let race_hash: H256 = alloy::primitives::keccak256(&race_code).0.into();
                    let mut b = db.prepare_write_batch().unwrap();
                    db.write_code(&mut b, race_hash, race_code.clone()).unwrap();
                    db.commit(b).unwrap();

                    let barrier = Arc::new(std::sync::Barrier::new(2));
                    let db_raw = db.clone();
                    let b_raw = barrier.clone();
                    let wrapped_evm = wrapped.clone();
                    std::thread::scope(|s| {
                        s.spawn(move || {
                            b_raw.wait();
                            assert_eq!(db_raw.read_code(race_hash).unwrap(), Some(race_code));
                        });
                        s.spawn(move || {
                            barrier.wait();
                            let c = crate::interface::StateDB::<crate::interface::RevmState>::code_by_hash(
                                &wrapped_evm,
                                race_hash,
                            )
                            .unwrap();
                            assert!(!c.is_empty());
                        });
                    });
                    // Assert immediately after joining both racing threads (no follow-up repair read).
                    assert_eq!(raw_cache.peek(&race_hash), Some(CachedCode::AnalyzedRef));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }
}

#[cfg(test)]
mod rewind_tests {
    use super::*;
    use crate::db::StateDBWrapper;
    use crate::interface::EvmStorageWrite;
    use leafage_evm_types::{AccountStorageDiff, BlockStorageDiff, IndexValuePair};

    fn make_block_info_at(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
        let mut raw = RawHeader::default();
        raw.number = number;
        raw.parent_hash = parent_hash;
        BlockInfo::new(Block {
            header: Header {
                hash,
                inner: raw,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn make_diff(addr: H256, slot: H256, balance: u64, nonce: u64, value: u64) -> BlockStorageDiff {
        BlockStorageDiff {
            new_accounts: vec![NewAccount {
                address: addr,
                balance: U256::from(balance),
                nonce,
                code_hash: KECCAK256_EMPTY.0.into(),
            }],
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

    /// Archive-mode counterpart of the snapshot rewind invariant test: an
    /// empty-diff `update_block` must move the committed-head pointer
    /// without touching the height-versioned state, reads pinned at the
    /// rewound head must see that height's values (not the newer ones),
    /// and replaying the skipped diff must converge back to the old head.
    #[test]
    fn test_empty_diff_update_block_rewinds_head_pointer_archive() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-rewind-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let latest = |db: &Arc<DataBaseRef>| {
                StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                )
            };

            let addr = H256::repeat_byte(0xaa);
            let slot = H256::repeat_byte(0x01);

            let block1 = make_block_info_at(1, H256::repeat_byte(0x11), H256::ZERO);
            latest(&db)
                .update_block(block1.clone(), make_diff(addr, slot, 100, 1, 7))
                .unwrap();
            let block2 = make_block_info_at(2, H256::repeat_byte(0x22), block1.header.hash);
            let diff2 = make_diff(addr, slot, 200, 2, 9);
            latest(&db)
                .update_block(block2.clone(), diff2.clone())
                .unwrap();

            // Rewind the head pointer to block 1 with an empty diff.
            latest(&db)
                .update_block(block1.clone(), BlockStorageDiff::default())
                .unwrap();
            let state = latest(&db);
            let head = state.last_committed_block().unwrap().unwrap();
            assert_eq!(head.header.number, 1);
            assert_eq!(head.header.hash, block1.header.hash);

            // A handle pinned at the rewound head sees block-1 values...
            let account = state.0.read_account(addr).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(100));
            assert_eq!(account.nonce, 1);
            assert_eq!(state.0.read_storage(addr, slot).unwrap(), U256::from(7));

            // ...while the block-2 versions remain queryable as history.
            let state_at_2 = StateDBWrapper(
                db.db_at(BlockId::Number(BlockNumberOrTag::Number(2)))
                    .unwrap()
                    .unwrap(),
            );
            let account = state_at_2.0.read_account(addr).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(200));
            assert_eq!(
                state_at_2.0.read_storage(addr, slot).unwrap(),
                U256::from(9)
            );

            // Replaying block 2's diff converges back to the old head.
            latest(&db).update_block(block2.clone(), diff2).unwrap();
            let state = latest(&db);
            let head = state.last_committed_block().unwrap().unwrap();
            assert_eq!(head.header.number, 2);
            assert_eq!(head.header.hash, block2.header.hash);
            let account = state.0.read_account(addr).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(200));
            assert_eq!(state.0.read_storage(addr, slot).unwrap(), U256::from(9));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The code cache is content-addressed, so a repeat read must be served
    /// from memory: after the first read fills the cache, deleting the row
    /// from the HashToCode CF must not make the code unreadable.
    #[test]
    fn test_code_cache_serves_repeat_reads_without_disk() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Restore the process-global env var when the test ends (or panics)
        // so later tests in this process see the default cache config.
        struct EnvGuard(Option<String>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("ARCHIVE_CODE_CACHE_MB", v),
                    None => std::env::remove_var("ARCHIVE_CODE_CACHE_MB"),
                }
            }
        }
        let _env = EnvGuard(std::env::var("ARCHIVE_CODE_CACHE_MB").ok());
        std::env::set_var("ARCHIVE_CODE_CACHE_MB", "64");
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-code-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));

            let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40, 0x52]);
            let code_hash: H256 = alloy::primitives::keccak256(&code).0.into();
            let mut batch = db.prepare_write_batch().unwrap();
            db.write_code(&mut batch, code_hash, code.clone()).unwrap();
            db.commit(batch).unwrap();

            // Unknown hash: miss straight through to the CF, not cached.
            assert_eq!(db.read_code(H256::repeat_byte(0xee)).unwrap(), None);

            // First read fills the cache from disk.
            assert_eq!(db.read_code(code_hash).unwrap(), Some(code.clone()));

            // Remove the row from the CF; the cached entry must still serve it.
            let cf = db
                .db
                .cf_handle(StorageTypeColumn::HashToCode.to_str())
                .unwrap();
            let code_hash_bytes: [u8; 32] = code_hash.into();
            db.db.delete_cf(cf, code_hash_bytes).unwrap();
            assert_eq!(db.read_code(code_hash).unwrap(), Some(code));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// db_at(Latest) must resolve the head's number and block info from the
    /// latest hash alone (no num → hash → info round-trip), on both an empty
    /// and a populated DB.
    #[test]
    fn test_db_at_latest_resolves_number_and_info() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-db-at-latest-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));

            // Empty DB: a handle pinned at height 0 with no block info.
            let state = db
                .db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            assert_eq!(state.block_num, 0);
            assert!(state.block_info.is_none());

            let addr = H256::repeat_byte(0xaa);
            let slot = H256::repeat_byte(0x01);
            let block1 = make_block_info_at(1, H256::repeat_byte(0x11), H256::ZERO);
            StateDBWrapper(state)
                .update_block(block1.clone(), make_diff(addr, slot, 100, 1, 7))
                .unwrap();

            let state = db
                .db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            assert_eq!(state.block_num, 1);
            let info = state.block_info.as_ref().unwrap();
            assert_eq!(info.header.hash, block1.header.hash);
            assert_eq!(info.header.number, 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod inverted_encoding_tests {
    use super::*;
    use crate::db::{LatestStateDBIterator, StateDBRead, StateDBWrapper};
    use crate::interface::EvmStorageWrite;
    use leafage_evm_types::{AccountStorageDiff, BlockStorageDiff, IndexValuePair};

    fn block_info(number: u64) -> BlockInfo {
        let mut raw = RawHeader::default();
        raw.number = number;
        BlockInfo::new(Block {
            header: Header {
                hash: H256::with_last_byte(number as u8),
                inner: raw,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn slot_diff(addr: H256, slot: H256, balance: u64, value: u64) -> BlockStorageDiff {
        BlockStorageDiff {
            new_accounts: vec![NewAccount {
                address: addr,
                balance: U256::from(balance),
                nonce: 1,
                code_hash: KECCAK256_EMPTY.0.into(),
            }],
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

    /// End-to-end versioned read/write round-trip, parameterized by encoding
    /// mode. Writing a slot at blocks 5/10/20 and reading at arbitrary heights
    /// must return the greatest version <= H, absence below the first write,
    /// and the latest-state iterators must surface the newest version — under
    /// BOTH the legacy ascending and the inverted descending encodings.
    fn run_versioned_roundtrip(inverted: bool) {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(inverted);
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-enc-{}-{}",
            inverted,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let addr = H256::repeat_byte(0xab);
            let slot = H256::repeat_byte(0x01);

            // Contiguous blocks 1..=20; the slot/account change only at 5/10/20.
            for n in 1..=20u64 {
                let diff = match n {
                    5 => slot_diff(addr, slot, 100, 7),
                    10 => slot_diff(addr, slot, 200, 9),
                    20 => slot_diff(addr, slot, 300, 11),
                    _ => BlockStorageDiff::default(),
                };
                let state = StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                );
                state.update_block(block_info(n), diff).unwrap();
            }

            let at = |n: u64| {
                db.db_at(BlockId::Number(BlockNumberOrTag::Number(n)))
                    .unwrap()
                    .unwrap()
            };

            // Below the first write: slot empty, account absent.
            assert_eq!(at(4).read_storage(addr, slot).unwrap(), U256::ZERO);
            assert!(at(4).read_account(addr).unwrap().is_none());

            // greatest version <= H at and between change points.
            for (h, val, bal) in [
                (5u64, 7u64, 100u64),
                (7, 7, 100),
                (9, 7, 100),
                (10, 9, 200),
                (15, 9, 200),
                (19, 9, 200),
                (20, 11, 300),
            ] {
                assert_eq!(
                    at(h).read_storage(addr, slot).unwrap(),
                    U256::from(val),
                    "storage at height {h} (inverted={inverted})"
                );
                assert_eq!(
                    at(h).read_account(addr).unwrap().unwrap().balance,
                    U256::from(bal),
                    "balance at height {h} (inverted={inverted})"
                );
            }

            // Latest-state iterators surface the newest version.
            let storages: Vec<_> = db.storage_iter().map(|r| r.unwrap()).collect();
            assert_eq!(storages, vec![(addr, slot, U256::from(11))]);
            let accounts: Vec<_> = db.account_iter().map(|r| r.unwrap()).collect();
            assert_eq!(accounts.len(), 1);
            assert_eq!(accounts[0].0, addr);
            assert_eq!(accounts[0].1.balance, U256::from(300));
        }
        let _ = std::fs::remove_dir_all(&dir);
        // Restore the default so other tests aren't affected.
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }

    /// Reads through the state cache must match the archive at every height,
    /// in any order and repeated (hits, extended spans, probed spans).
    fn run_state_cache_consistency(inverted: bool) {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(inverted);
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-state-cache-{}-{}",
            inverted,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            assert!(db.state_cache.is_some(), "cache on by default");
            let addr = H256::repeat_byte(0xcd);
            let slot = H256::repeat_byte(0x02);
            let never_written = H256::repeat_byte(0x03);
            // (block, slot value, balance) at the change points.
            let changes = [
                (5u64, 7u64, 100u64),
                (10, 9, 200),
                (20, 11, 300),
                (30, 13, 400),
            ];
            for n in 1..=40u64 {
                let diff = match changes.iter().find(|c| c.0 == n) {
                    Some(&(_, value, balance)) => slot_diff(addr, slot, balance, value),
                    None => BlockStorageDiff::default(),
                };
                let state = StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                );
                state.update_block(block_info(n), diff).unwrap();
            }
            let at = |n: u64| {
                db.db_at(BlockId::Number(BlockNumberOrTag::Number(n)))
                    .unwrap()
                    .unwrap()
            };
            let check = |changes: &[(u64, u64, u64)], h: u64| {
                let expected = changes.iter().rev().find(|c| c.0 <= h);
                let state = at(h);
                assert_eq!(
                    state.read_storage_and_height(addr, slot).unwrap(),
                    match expected {
                        Some(&(block, value, _)) => (U256::from(value), Some(block)),
                        None => (U256::ZERO, None),
                    },
                    "storage at {h} (inverted={inverted})"
                );
                assert_eq!(
                    state.read_account(addr).unwrap().map(|a| a.balance),
                    expected.map(|c| U256::from(c.2)),
                    "account at {h} (inverted={inverted})"
                );
                assert_eq!(state.read_storage(addr, never_written).unwrap(), U256::ZERO);
            };
            let heights = [
                33u64, 4, 12, 40, 5, 9, 19, 20, 1, 29, 30, 10, 25, 7, 38, 15, 21,
            ];
            for _ in 0..3 {
                for h in heights {
                    check(&changes, h);
                }
            }
            // The cache now serves the slot without a seek.
            let cache = db.state_cache.as_ref().unwrap();
            let mut slot_key = [0u8; 64];
            slot_key[..32].copy_from_slice(addr.as_slice());
            slot_key[32..].copy_from_slice(slot.as_slice());
            assert!(matches!(
                cache.storage.lookup(&slot_key, 12),
                Lookup::Hit(_)
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }

    /// Versions above a reader's head (in service: blocks committed after it
    /// took the head; here: futures an old pointer-only rewind left) must not
    /// stretch a span past the head, and a reader above the head must not use
    /// the cache, or the next append would leave the span stale.
    #[test]
    fn test_state_cache_after_head_only_rewind() {
        use crate::db::StateDBWrite;
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(true);
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-state-cache-rewind-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let addr = H256::repeat_byte(0xef);
        let slot = H256::repeat_byte(0x04);
        let commit = |db: &Arc<DataBaseRef>, n: u64, value: Option<u64>| {
            let state = StateDBWrapper(
                db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                    .unwrap()
                    .unwrap(),
            );
            let diff =
                value.map_or_else(BlockStorageDiff::default, |v| slot_diff(addr, slot, v, v));
            state.update_block(block_info(n), diff).unwrap();
        };
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            for n in 1..=40u64 {
                commit(&db, n, [10u64, 30].contains(&n).then_some(n));
            }
            // Head-only rewind to 20: move the latest pointer, keep the rest.
            let mut batch = db.prepare_write_batch().unwrap();
            db.write_latest_block_hash(&mut batch, block_info(20).header.hash)
                .unwrap();
            db.commit(batch).unwrap();
        }
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let read = |n: u64| {
                db.db_at(BlockId::Number(BlockNumberOrTag::Number(n)))
                    .unwrap()
                    .unwrap()
                    .read_storage_and_height(addr, slot)
                    .unwrap()
            };
            // Second read probes (below the head, which would not): the next
            // version (30) is above the head, so the span stops at the head.
            assert_eq!(read(15), (U256::from(10), Some(10)));
            assert_eq!(read(19), (U256::from(10), Some(10)));
            let mut slot_key = [0u8; 64];
            slot_key[..32].copy_from_slice(addr.as_slice());
            slot_key[32..].copy_from_slice(slot.as_slice());
            let cache = db.state_cache.as_ref().unwrap();
            assert!(matches!(
                cache.storage.lookup(&slot_key, 20),
                Lookup::Hit(Span { lo: 10, hi: 20, .. })
            ));
            assert!(matches!(
                cache.storage.lookup(&slot_key, 21),
                Lookup::Miss(_)
            ));
            assert_eq!(read(20), (U256::from(10), Some(10)));
            assert_eq!(read(25), (U256::from(10), Some(10)));
            // Append block 21 on the head: reads from 21 on see its version.
            commit(&db, 21, Some(777));
            assert_eq!(read(21), (U256::from(777), Some(21)));
            assert_eq!(read(25), (U256::from(777), Some(21)));
            assert_eq!(read(20), (U256::from(10), Some(10)));
        }
        let _ = std::fs::remove_dir_all(&dir);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }

    #[test]
    fn test_state_cache_matches_archive_inverted() {
        run_state_cache_consistency(true);
    }

    #[test]
    fn test_state_cache_matches_archive_legacy() {
        run_state_cache_consistency(false);
    }

    #[test]
    fn test_versioned_read_greatest_leq_height_inverted() {
        run_versioned_roundtrip(true);
    }

    #[test]
    fn test_versioned_read_greatest_leq_height_legacy() {
        run_versioned_roundtrip(false);
    }

    /// Deleting an account zeroes the storage it held, as of the deletion,
    /// while the deleting block's own writes and later ones still win.
    fn run_delete_clears_storage(inverted: bool) {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(inverted);
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-clear-{}-{}",
            inverted,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let addr = H256::repeat_byte(0xab);
            // Sorts right after `addr`; its storage must stay.
            let next = H256::repeat_byte(0xac);
            let (a, b, c) = (
                H256::repeat_byte(0x01),
                H256::repeat_byte(0x02),
                H256::repeat_byte(0x03),
            );
            let slots = |address: H256, pairs: &[(H256, u64)]| AccountStorageDiff {
                address,
                diffs: pairs
                    .iter()
                    .map(|(index, value)| IndexValuePair {
                        index: *index,
                        value: U256::from(*value),
                    })
                    .collect(),
            };
            let blocks = [
                // 1: a = 7, b = 9; next's b = 1.
                BlockStorageDiff {
                    storage_diffs: vec![slots(addr, &[(a, 7), (b, 9)]), slots(next, &[(b, 1)])],
                    ..slot_diff(addr, c, 100, 0)
                },
                // 2: b = 0.
                BlockStorageDiff {
                    storage_diffs: vec![slots(addr, &[(b, 0)])],
                    ..Default::default()
                },
                // 3: deleted.
                BlockStorageDiff {
                    deleted_accounts: vec![addr],
                    ..Default::default()
                },
                // 4: created again, b = 5.
                slot_diff(addr, b, 0, 5),
                // 5: deleted, with a = 11 written in the same block.
                BlockStorageDiff {
                    deleted_accounts: vec![addr],
                    storage_diffs: vec![slots(addr, &[(a, 11)])],
                    ..Default::default()
                },
            ];
            for (n, diff) in (1u64..).zip(blocks) {
                let state = StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                );
                state.update_block(block_info(n), diff).unwrap();
            }
            let at = |n: u64| {
                db.db_at(BlockId::Number(BlockNumberOrTag::Number(n)))
                    .unwrap()
                    .unwrap()
            };
            let values =
                |n: u64| [a, b, c].map(|slot| at(n).read_storage(addr, slot).unwrap().to::<u64>());
            assert_eq!(values(2), [7, 0, 0], "inverted={inverted}");
            assert_eq!(at(2).storage_slots(addr).unwrap(), vec![(a, U256::from(7))]);
            assert_eq!(values(3), [0, 0, 0], "inverted={inverted}");
            assert!(at(3).storage_slots(addr).unwrap().is_empty());
            assert_eq!(values(4), [0, 5, 0], "inverted={inverted}");
            assert_eq!(values(5), [11, 0, 0], "inverted={inverted}");
            assert_eq!(at(5).read_storage(next, b).unwrap(), U256::from(1));
            // The zero is a version of the deleting block.
            assert_eq!(
                at(4).read_storage_and_height(addr, a).unwrap(),
                (U256::ZERO, Some(3))
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }

    #[test]
    fn test_delete_clears_storage_inverted() {
        run_delete_clears_storage(true);
    }

    #[test]
    fn test_delete_clears_storage_legacy() {
        run_delete_clears_storage(false);
    }

    /// Tip state of a small archive, scanned with the latest-state iterators.
    /// Under inverted encoding those seek from an address's newest record
    /// straight to the next address, so this covers what a seek could get
    /// wrong: dropping the address it lands on, stopping at an address nothing
    /// sorts after (`0xff..`), or surfacing a record that is no longer the tip.
    fn scan_tip_state(inverted: bool) -> (Vec<(H256, U256)>, Vec<(H256, H256, U256)>) {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(inverted);
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-scan-{}-{}",
            inverted,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let scanned = {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let write = |n: u64, diff: BlockStorageDiff| {
                let state = StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                );
                state.update_block(block_info(n), diff).unwrap();
            };

            let (first, next_to_first, gone, last) = scan_addresses();
            let (slot, next_slot) = scan_slots();

            // Every address gets a version tail, so a scan that keeps reading
            // instead of seeking still has to pick the newest record.
            write(1, slot_diff(first, slot, 10, 1));
            write(2, slot_diff(next_to_first, slot, 20, 2));
            write(3, slot_diff(gone, slot, 30, 4));
            write(4, slot_diff(last, slot, 30, 3));
            write(5, slot_diff(first, slot, 11, 5));
            write(6, slot_diff(first, next_slot, 11, 7));
            write(7, slot_diff(next_to_first, slot, 12, 9));
            write(8, slot_diff(last, slot, 33, 3));
            // Gone at the tip: the account's newest record is a deletion and
            // the slot's newest value is zero. Neither may be scanned out.
            write(
                9,
                BlockStorageDiff {
                    deleted_accounts: vec![gone],
                    storage_diffs: vec![AccountStorageDiff {
                        address: gone,
                        diffs: vec![IndexValuePair {
                            index: slot,
                            value: U256::ZERO,
                        }],
                    }],
                    ..Default::default()
                },
            );
            write(10, BlockStorageDiff::default());
            // One tail longer than MAX_TAIL_WALK, so the scan has to fall back
            // to a seek to get past it; the short tails above stay on the walk.
            for n in 11..=deep_tail_tip() {
                write(n, slot_diff(first, slot, 100 + n, 200 + n));
            }

            let accounts = db
                .account_iter()
                .map(|r| {
                    let (address, account) = r.unwrap();
                    (address, account.balance)
                })
                .collect();
            let storages = db.storage_iter().map(|r| r.unwrap()).collect();
            (accounts, storages)
        };
        let _ = std::fs::remove_dir_all(&dir);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
        scanned
    }

    /// Ascending by key. `first` and `next_to_first` differ only in their last
    /// byte, so a seek that overshoots by one key drops `next_to_first`; `last`
    /// is the address nothing sorts after.
    fn scan_addresses() -> (H256, H256, H256, H256) {
        (
            H256::repeat_byte(0x11),
            adjacent(H256::repeat_byte(0x11)),
            H256::repeat_byte(0x22),
            H256::repeat_byte(0xff),
        )
    }

    /// The very next key after `key`, i.e. its last byte incremented.
    fn adjacent(key: H256) -> H256 {
        let mut bytes: [u8; 32] = key.into();
        bytes[31] += 1;
        H256::from(bytes)
    }

    /// The last block of the deep version tail `scan_tip_state` writes for
    /// `first`: long enough that the scans have to seek past it rather than
    /// walk it out.
    fn deep_tail_tip() -> u64 {
        10 + 2 * super::MAX_TAIL_WALK as u64
    }

    /// Two slots of one address, likewise adjacent.
    fn scan_slots() -> (H256, H256) {
        let slot = H256::repeat_byte(0x01);
        (slot, adjacent(slot))
    }

    #[test]
    fn test_latest_state_scans_return_tip_state_under_both_encodings() {
        let (first, next_to_first, gone, last) = scan_addresses();
        let (slot, next_slot) = scan_slots();
        let want_accounts = vec![
            (first, U256::from(100 + deep_tail_tip())),
            (next_to_first, U256::from(12)),
            (last, U256::from(33)),
        ];
        let want_storages = vec![
            (first, slot, U256::from(200 + deep_tail_tip())),
            (first, next_slot, U256::from(7)),
            (next_to_first, slot, U256::from(9)),
            (last, slot, U256::from(3)),
        ];

        for inverted in [true, false] {
            let (accounts, storages) = scan_tip_state(inverted);
            assert_eq!(accounts, want_accounts, "accounts (inverted={inverted})");
            assert_eq!(storages, want_storages, "storages (inverted={inverted})");
            assert!(
                !accounts.iter().any(|(address, _)| *address == gone),
                "deleted account surfaced (inverted={inverted})"
            );
        }
    }

    /// Legacy DBs built before #104 carry orphaned dual-write "latest" pointers
    /// at `address(‖slot) ‖ u64::MAX`. When such a pointer is *stale* (the
    /// account/slot was modified after the node upgraded past #104, so only the
    /// historical record was rewritten), the latest-state iterators must still
    /// surface the real newest version — not the frozen sentinel. This is the
    /// db-migrate lost/wrong-slot bug; the iterators must skip the sentinel.
    #[test]
    fn test_iterators_skip_stale_dual_write_sentinel_legacy() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
        let dir =
            std::env::temp_dir().join(format!("leafage-archive-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let addr = H256::repeat_byte(0xcd);
            let slot = H256::repeat_byte(0x02);

            // Real history: account/slot change at blocks 5/10/20; the true
            // newest state is balance 300 / slot value 11.
            for n in 1..=20u64 {
                let diff = match n {
                    5 => slot_diff(addr, slot, 100, 7),
                    10 => slot_diff(addr, slot, 200, 9),
                    20 => slot_diff(addr, slot, 300, 11),
                    _ => BlockStorageDiff::default(),
                };
                let state = StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                );
                state.update_block(block_info(n), diff).unwrap();
            }

            // Inject STALE orphaned dual-write sentinels (address(‖slot) ‖
            // u64::MAX) holding an early state (balance 100 / slot value 7), as
            // a pre-#104 DB would carry after later single-write updates.
            let acct_cf = db
                .db
                .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
                .unwrap();
            let stale_acct = crate::db_impl::archive_encoding::encode_slim_account(NewAccount {
                address: addr,
                balance: U256::from(100u64),
                nonce: 1,
                code_hash: KECCAK256_EMPTY.0.into(),
            });
            db.db
                .put_cf(
                    acct_cf,
                    crate::db_impl::archive_encoding::encode_account_key(addr, u64::MAX),
                    &stale_acct,
                )
                .unwrap();

            let stor_cf = db
                .db
                .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
                .unwrap();
            let stale_val: [u8; 32] = U256::from(7u64).to_be_bytes();
            db.db
                .put_cf(
                    stor_cf,
                    crate::db_impl::archive_encoding::encode_storage_key(addr, slot, u64::MAX),
                    stale_val,
                )
                .unwrap();

            // Latest-state iterators must surface the REAL newest, not the
            // stale sentinel (which without the fix sorts last and wins).
            let accounts: Vec<_> = db.account_iter().map(|r| r.unwrap()).collect();
            assert_eq!(accounts.len(), 1);
            assert_eq!(
                accounts[0].1.balance,
                U256::from(300u64),
                "account_iter must pick real newest balance, not stale u64::MAX sentinel"
            );

            let storages: Vec<_> = db.storage_iter().map(|r| r.unwrap()).collect();
            assert_eq!(
                storages,
                vec![(addr, slot, U256::from(11u64))],
                "storage_iter must pick real newest slot, not stale u64::MAX sentinel"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }

    /// End-to-end offline re-encode: build a LEGACY archive (with a stale
    /// dual-write sentinel), run `reencode_legacy_to_inverted`, then open the
    /// result as INVERTED and confirm every historical read matches and the
    /// sentinel was dropped (so the real newest version wins).
    #[test]
    fn test_reencode_legacy_to_inverted_roundtrip() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = std::env::temp_dir().join(format!("leafage-reencode-{}", std::process::id()));
        let src_dir = base.join("legacy");
        let dst_dir = base.join("inverted");
        let _ = std::fs::remove_dir_all(&base);

        let addr = H256::repeat_byte(0xab);
        let slot = H256::repeat_byte(0x01);

        // 1) Build the LEGACY source.
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
        {
            let db = Arc::new(DataBaseRef::open(&src_dir, 64, false, false));
            for n in 1..=20u64 {
                let diff = match n {
                    5 => slot_diff(addr, slot, 100, 7),
                    10 => slot_diff(addr, slot, 200, 9),
                    20 => slot_diff(addr, slot, 300, 11),
                    _ => BlockStorageDiff::default(),
                };
                let state = StateDBWrapper(
                    db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                        .unwrap()
                        .unwrap(),
                );
                state.update_block(block_info(n), diff).unwrap();
            }
            // Inject STALE orphaned dual-write sentinels (legacy tail u64::MAX)
            // with values that must NOT survive the re-encode.
            let acct_cf = db
                .db
                .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
                .unwrap();
            let stale_acct = crate::db_impl::archive_encoding::encode_slim_account(NewAccount {
                address: addr,
                balance: U256::from(999u64),
                nonce: 1,
                code_hash: KECCAK256_EMPTY.0.into(),
            });
            db.db
                .put_cf(
                    acct_cf,
                    crate::db_impl::archive_encoding::encode_account_key(addr, u64::MAX),
                    &stale_acct,
                )
                .unwrap();
            let stor_cf = db
                .db
                .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
                .unwrap();
            let stale_val: [u8; 32] = U256::from(77u64).to_be_bytes();
            db.db
                .put_cf(
                    stor_cf,
                    crate::db_impl::archive_encoding::encode_storage_key(addr, slot, u64::MAX),
                    stale_val,
                )
                .unwrap();
        } // src DataBaseRef dropped here -> flushed, singleton released

        // 2) Re-encode legacy -> inverted (raw handles; src untouched). Use
        //    jobs=4 to exercise the parallel sharded path.
        DataBaseRef::reencode_legacy_to_inverted(&src_dir, &dst_dir, 64, 4, 0).unwrap();

        // 3) Open the result WITHOUT setting the inverted flag — the DB's
        //    encoding marker must auto-align it (self-describing), proving the
        //    node can't mistake an inverted DB for a legacy one.
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
        {
            let db = Arc::new(DataBaseRef::open(&dst_dir, 64, false, false));
            assert!(
                crate::db_impl::archive_encoding::inverted_block_encoding(),
                "open() must auto-align the encoding flag from the DB marker"
            );
            let at = |n: u64| {
                db.db_at(BlockId::Number(BlockNumberOrTag::Number(n)))
                    .unwrap()
                    .unwrap()
            };
            // Below first write: absent/zero.
            assert_eq!(at(4).read_storage(addr, slot).unwrap(), U256::ZERO);
            assert!(at(4).read_account(addr).unwrap().is_none());
            // greatest version <= H across change points.
            for (h, val, bal) in [
                (5u64, 7u64, 100u64),
                (9, 7, 100),
                (10, 9, 200),
                (19, 9, 200),
                (20, 11, 300),
            ] {
                assert_eq!(
                    at(h).read_storage(addr, slot).unwrap(),
                    U256::from(val),
                    "storage at height {h} after re-encode"
                );
                assert_eq!(
                    at(h).read_account(addr).unwrap().unwrap().balance,
                    U256::from(bal),
                    "balance at height {h} after re-encode"
                );
            }
            // Latest-state iterators surface the REAL newest, not the dropped
            // sentinel (999 / 77).
            let storages: Vec<_> = db.storage_iter().map(|r| r.unwrap()).collect();
            assert_eq!(storages, vec![(addr, slot, U256::from(11u64))]);
            let accounts: Vec<_> = db.account_iter().map(|r| r.unwrap()).collect();
            assert_eq!(accounts.len(), 1);
            assert_eq!(accounts[0].1.balance, U256::from(300u64));
        }
        let _ = std::fs::remove_dir_all(&base);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }
}

#[cfg(test)]
mod reencode_buffer_tests {
    use super::*;

    #[test]
    fn test_reencode_buffered_matches_unlimited() {
        let base = std::env::temp_dir().join(format!("reencode-buffer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for (col, prefix_len) in [
            (StorageTypeColumn::AddressToAccount, 32),
            (StorageTypeColumn::AddressToStorage, 64),
        ] {
            let dir = base.join(col.to_str());
            std::fs::create_dir_all(&dir).unwrap();
            let mut opts = Options::default();
            opts.create_if_missing(true);
            opts.create_missing_column_families(true);
            let src = DB::open_cf(&opts, dir.join("src"), [col.to_str()]).unwrap();
            for prefix in [0x10, 0x11] {
                for block in 0..20u64 {
                    let mut key = vec![prefix; prefix_len];
                    key.extend_from_slice(&[0; 24]);
                    key.extend_from_slice(&block.to_be_bytes());
                    src.put_cf(
                        src.cf_handle(col.to_str()).unwrap(),
                        key,
                        block.to_be_bytes(),
                    )
                    .unwrap();
                }
            }
            let mut baseline = None;
            for limit in [0, 256] {
                let dst =
                    DB::open_cf(&opts, dir.join(format!("dst-{limit}")), [col.to_str()]).unwrap();
                let tmp = dir.join(format!("sst-{limit}"));
                std::fs::create_dir_all(&tmp).unwrap();
                assert_eq!(
                    reencode_versioned_cf(
                        &src,
                        &dst,
                        col,
                        prefix_len,
                        1,
                        limit,
                        &sst_writer_options(),
                        &tmp,
                        1 << 20,
                    )
                    .unwrap(),
                    (40, 0),
                );
                let records: Vec<_> = dst
                    .iterator_cf(dst.cf_handle(col.to_str()).unwrap(), IteratorMode::Start)
                    .map(Result::unwrap)
                    .collect();
                if let Some(expected) = &baseline {
                    assert_eq!(&records, expected);
                } else {
                    baseline = Some(records);
                }
            }
        }
        std::fs::remove_dir_all(base).unwrap();
    }
}

#[cfg(test)]
mod scan_completeness_tests {
    use super::*;
    use crate::db::StateDBWrite;

    fn addr(i: u64) -> H256 {
        // Spread addresses across the keyspace by varying the high bytes, so
        // distinct prefixes land in different SST key ranges / files.
        let mut b = [0u8; 32];
        b[0..8].copy_from_slice(&i.to_be_bytes());
        H256::from(b)
    }

    /// Settles empirically that a full-CF scan over the prefix-extractor
    /// `AddressToStorage` CF (binary-search index, skiplist memtable) returns
    /// every key in the shipped read mode (`rocksdb_read_options`, i.e. prefix
    /// seek) — no `total_order_seek` required. Writes N distinct `address||slot`
    /// prefixes across many overlapping flushed L0 SSTs (and again after a
    /// compaction), then asserts the full scan is complete in both layouts.
    /// This is the regression guard for reverting the `total_order_seek` change.
    #[test]
    fn test_full_scan_completeness_prefix_mode() {
        let _g = super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
        let dir =
            std::env::temp_dir().join(format!("leafage-archive-scan-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBaseRef::open(&dir, 64, false, false));
            let slot = H256::repeat_byte(0x01);
            let n: u64 = 20_000;
            let per_batch: u64 = 1_000;

            // Interleave so each flushed L0 SST spans the whole keyspace ->
            // all L0 files OVERLAP, forcing the merging iterator to combine
            // every SST during a full scan (the layout most likely to expose
            // a prefix-mode skip).
            let batches = n / per_batch;
            for b in 0..batches {
                let mut batch = db.prepare_write_batch().unwrap();
                let mut j = b;
                while j < n {
                    db.write_storage(&mut batch, addr(j), slot, 1, U256::from(j + 1))
                        .unwrap();
                    j += batches;
                }
                db.commit(batch).unwrap();
                db.flush().unwrap();
            }

            let cf = db
                .db
                .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
                .unwrap();
            let count =
                |opts: ReadOptions| db.db.iterator_cf_opt(cf, opts, IteratorMode::Start).count();

            let prefix_l0 = count(rocksdb_read_options());
            eprintln!("[scan-test] L0 (multi-SST): expected={n} prefix_mode={prefix_l0}");

            // Compact to push into deeper levels, then re-count.
            db.compact().unwrap();
            let prefix_compacted = count(rocksdb_read_options());
            eprintln!("[scan-test] compacted: expected={n} prefix_mode={prefix_compacted}");

            // The shipped prefix-mode full scan must be complete in both layouts;
            // this is why total_order_seek is unnecessary.
            assert_eq!(prefix_l0 as u64, n, "prefix-mode scan missed keys in L0");
            assert_eq!(
                prefix_compacted as u64, n,
                "prefix-mode scan missed keys after compaction"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
    }

    #[test]
    fn multiple_archive_dbs_coexist_without_clobbering() {
        let _lock = ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::db_impl::archive_encoding::set_inverted_block_encoding(false);
        let dir_a = std::env::temp_dir()
            .join(format!("leafage-archive-coexist-a-{}", std::process::id()));
        let dir_b = std::env::temp_dir()
            .join(format!("leafage-archive-coexist-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        {
            let db_a = Arc::new(DataBaseRef::open(&dir_a, 16, false, false));
            let db_b = Arc::new(DataBaseRef::open(&dir_b, 16, false, false));
            let slot = H256::repeat_byte(0x07);

            let mut batch_a = db_a.prepare_write_batch().unwrap();
            db_a.write_storage(&mut batch_a, addr(1), slot, 1, U256::from(111u64))
                .unwrap();
            db_a.commit(batch_a).unwrap();

            let mut batch_b = db_b.prepare_write_batch().unwrap();
            db_b.write_storage(&mut batch_b, addr(1), slot, 1, U256::from(222u64))
                .unwrap();
            db_b.commit(batch_b).unwrap();

            let items_a: Vec<_> = db_a.storage_iter_walking().map(Result::unwrap).collect();
            let items_b: Vec<_> = db_b.storage_iter_walking().map(Result::unwrap).collect();
            assert_eq!(items_a, vec![(addr(1), slot, U256::from(111u64))]);
            assert_eq!(items_b, vec![(addr(1), slot, U256::from(222u64))]);
        }
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}
