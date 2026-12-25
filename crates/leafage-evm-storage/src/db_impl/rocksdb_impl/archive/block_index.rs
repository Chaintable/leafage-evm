//! Block infos keyed by number (CF `7`), found by hash through an index of
//! the canonical blocks backed by a read-only `mmap` of [`FILE`].
//!
//! Requests name historical blocks by hash. `BlockHashToBlockInfo` (CF `2`) is
//! keyed by hash, so consecutive blocks lie in unrelated data blocks and a
//! replay over a range of blocks reads one data block per block. CF `7` holds
//! the same records keyed by number in 16KB blocks, so consecutive blocks
//! share their data blocks. Each record starts with its block hash, so a
//! lookup that reaches another block through a shared hash prefix tries the
//! next candidate.
//!
//! An archive keeps its block infos in one of the two CFs. With
//! `ARCHIVE_BLOCK_INDEX=1` a new database is created with CF `7`, and opening
//! one with CF `2` moves them before the open returns: the canonical records
//! of CF `2` are copied into CF `7`, then CF `2` is dropped. A move that is
//! interrupted starts over at the next open.
//!
//! The index splits the blocks into 256 shards by the hash's first byte.
//! Within a shard, the next bits of the hash pick a bucket, about 8 blocks
//! each, and the 8 bits after them are kept as a fingerprint next to the
//! block number: 5 bytes per block and 4 per bucket (~0.7GB for bsc, ~2.6GB
//! for arbitrum). Block numbers must fit in a `u32`.
//!
//! The index is saved to [`FILE`] in the database directory and mapped
//! read-only (`PROT_READ | MAP_SHARED`, `MADV_RANDOM`) so hot buckets stay in
//! the kernel's page cache while cold pages remain reclaimable instead of
//! occupying permanent heap RSS. Blocks committed after the last save stay in
//! a small in-memory `Recent` set and are merged into a new [`FILE`] (and
//! re-mapped) every [`MERGE_AT`] blocks. An open maps [`FILE`] and indexes the
//! blocks past its last one; it rebuilds [`FILE`] instead when the file is
//! missing, unreadable, ends at a block the archive no longer has (a rewind),
//! or has too few buckets for the chain.

use super::mmap::{fadvise_dontneed, Mmap};
use super::*;
use crate::db_impl::rocksdb_impl::sst::{ingest_external_file_options, sst_writer_options};
use arc_swap::ArcSwap;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Instant;

/// The move sorts CF `2` records by number in chunks of this size.
const CHUNK_BYTES: usize = if cfg!(test) { 4096 } else { 1 << 30 };

/// New blocks are merged into [`FILE`] in batches of this size.
const MERGE_AT: usize = if cfg!(test) { 4 } else { 1 << 20 };

/// Maximum tail blocks buffered in `Recent` during startup catch-up before an
/// intermediate merge runs.
const STARTUP_MERGE_AT: usize = if cfg!(test) { MERGE_AT } else { 8 << 20 };

/// Dirty bytes written to a temporary index file before syncing and dropping
/// them from the page cache, matching `v4/file.rs`.
const WRITE_SYNC_BYTES: usize = 32 << 20;

const SHARDS: usize = 256;
const HEADER_BYTES: usize = 64;
const CRC_BYTES: usize = 4;

/// The saved index, in the database directory.
pub(super) const FILE: &str = "LEAFAGE_BLOCK_INDEX";

const MAGIC: &[u8; 8] = b"LFBIDX01";

/// Threads that scan CF `3` / `blocks.pfx` when the index is rebuilt.
const SCAN_THREADS: usize = 8;

/// Minimum block count to use the bounded-memory partitioned spill rebuild
/// instead of keeping every `(code, number)` pair in RAM at once.
const PARTITIONED_REBUILD_MIN_BLOCKS: u64 = 4_000_000;

/// Entries buffered per shard per scan thread before spilling (`1024 * 8 B = 8 KiB`,
/// so `8 threads * 256 shards * 8 KiB = 16 MiB` total scan buffers).
const SPILL_FLUSH_ENTRIES: usize = 1024;

/// Shards loaded and sorted concurrently in phase 2 of partitioned rebuild
/// (`4/256` shards ≈ 67 MiB at 535M blocks).
const PARTITIONED_SORT_BATCH: usize = 4;

static SPILL_SEQ: AtomicU64 = AtomicU64::new(0);

fn cleanup_stale_spill_files(dir: &Path) {
    let prefix = format!("{FILE}.runs.tmp.");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> Result<(), Error> {
    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "short write to block index spill file",
                )
                .into());
            }
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> Result<(), Error> {
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading block index spill file",
                )
                .into());
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flush_shard_buf(
    shard_idx: usize,
    entries: &mut Vec<(u32, u32)>,
    raw_buf: &mut Vec<u8>,
    runs_file: &File,
    write_offset: &AtomicU64,
    synced_offset: &AtomicU64,
    shard_chunks: &[Mutex<Vec<(u64, u32, u32)>>],
    total_spilled: &AtomicU64,
) -> Result<(), Error> {
    if entries.is_empty() {
        return Ok(());
    }
    let count = entries.len();
    raw_buf.clear();
    raw_buf.reserve(count * 8);
    for &(c, number) in entries.iter() {
        raw_buf.extend_from_slice(&c.to_le_bytes());
        raw_buf.extend_from_slice(&number.to_le_bytes());
    }
    let crc = crc32fast::hash(raw_buf);
    let byte_len = raw_buf.len() as u64;
    let off = write_offset.fetch_add(byte_len, Ordering::Relaxed);
    write_all_at(runs_file, raw_buf, off)?;
    shard_chunks[shard_idx]
        .lock()
        .unwrap()
        .push((off, count as u32, crc));
    total_spilled.fetch_add(count as u64, Ordering::Relaxed);
    entries.clear();

    let end = off + byte_len;
    let prev_synced = synced_offset.load(Ordering::Relaxed);
    if end.saturating_sub(prev_synced) >= WRITE_SYNC_BYTES as u64
        && synced_offset
            .compare_exchange(prev_synced, end, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        runs_file.sync_data()?;
        fadvise_dontneed(runs_file);
    }
    Ok(())
}

// The file holds the arrays in little-endian memory order.
const _: () = assert!(cfg!(target_endian = "little"));

pub(super) fn enabled() -> bool {
    matches!(
        env::var("ARCHIVE_BLOCK_INDEX").as_deref(),
        Ok("1" | "true" | "TRUE")
    )
}

#[inline]
pub(super) fn key(number: u64) -> [u8; 8] {
    number.to_be_bytes()
}

/// A record of CF `7`: the block hash, then the CF `2` value.
pub(super) fn record(hash: H256, info: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(32 + info.len());
    record.extend_from_slice(hash.as_slice());
    record.extend_from_slice(info);
    record
}

/// A block to index: its hash and number.
pub(super) fn entry(hash: &H256, number: u64) -> Result<(H256, u32), Error> {
    let number = u32::try_from(number).map_err(|_| {
        Error::UnSupported(format!("block {number} is past the archive block index"))
    })?;
    Ok((*hash, number))
}

/// The hash's first 8 bytes: the shard, then the bucket and fingerprint.
#[inline]
fn prefix(hash: &H256) -> u64 {
    u64::from_be_bytes(hash[..8].try_into().unwrap())
}

#[inline]
fn shard_of(prefix: u64) -> usize {
    (prefix >> 56) as usize
}

/// `bucket << 8 | fingerprint` of a hash prefix, with `k` bucket bits.
#[inline]
fn code(prefix: u64, k: u32) -> u32 {
    ((prefix >> 24) as u32) >> (24 - k)
}

#[inline(always)]
fn read_u32_le(bytes: &[u8], index: usize) -> u32 {
    let at = index * 4;
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

/// The fewest bucket bits: a database synced from scratch by one process
/// keeps at most 16 blocks per bucket on average until 2^28 blocks, as
/// merges keep the buckets of the open.
const MIN_BUCKET_BITS: u32 = if cfg!(test) { 0 } else { 16 };

/// Bucket bits per shard for `blocks` blocks: about 8 blocks per bucket on
/// average.
fn bucket_bits(blocks: u64) -> u32 {
    let log2 = u64::BITS - blocks.saturating_sub(1).leading_zeros();
    log2.saturating_sub(11).clamp(MIN_BUCKET_BITS, 24)
}

/// Byte location and entry count of one shard within [`ShardData`].
#[derive(Clone, Copy, Default)]
struct ShardSpan {
    /// Byte offset of this shard's `offsets` array inside the backing buffer.
    pos: usize,
    /// Number of block entries in this shard (`offsets[1 << k]`).
    len: usize,
}

impl ShardSpan {
    #[inline]
    fn byte_len(self, k: u32) -> usize {
        ((1usize << k) + 1) * 4 + self.len * 5
    }
}

/// Backing storage of a serialized `LFBIDX01` shard image.
enum ShardData {
    Empty,
    Mapped(Mmap),
    /// Used only when no file path is configured (offline `BlockIndex::build`
    /// before `save_to`, or in-memory unit tests).
    Heap(Box<[u8]>),
}

impl ShardData {
    #[inline]
    fn as_slice(&self) -> Option<&[u8]> {
        match self {
            Self::Empty => None,
            Self::Mapped(mmap) => Some(mmap.as_slice()),
            Self::Heap(buf) => Some(buf),
        }
    }
}

/// Zero-copy view over one shard's `offsets`, `fingerprints` and `numbers`.
///
/// Uses byte slices rather than `&[u32]` because `fingerprints` has 1-byte
/// elements (`len` bytes), so `numbers` and subsequent shards are not
/// guaranteed to be 4-byte aligned when `len % 4 != 0`.
#[derive(Clone, Copy)]
struct ShardView<'a> {
    k: u32,
    len: usize,
    offsets: &'a [u8],
    fingerprints: &'a [u8],
    numbers: &'a [u8],
}

impl<'a> ShardView<'a> {
    #[inline]
    fn empty(k: u32) -> Self {
        Self {
            k,
            len: 0,
            offsets: &[],
            fingerprints: &[],
            numbers: &[],
        }
    }

    #[inline]
    fn bucket_range(&self, bucket: usize) -> std::ops::Range<usize> {
        let start = read_u32_le(self.offsets, bucket) as usize;
        let end = (read_u32_le(self.offsets, bucket + 1) as usize).min(self.len);
        start.min(end)..end
    }

    fn candidates(&self, prefix: u64, out: &mut Vec<u64>) {
        if self.len == 0 {
            return;
        }
        let c = code(prefix, self.k);
        let bucket = (c >> 8) as usize;
        let range = self.bucket_range(bucket);
        for (i, &fp) in self.fingerprints[range.clone()].iter().enumerate() {
            if fp == c as u8 {
                out.push(u64::from(read_u32_le(self.numbers, range.start + i)));
            }
        }
    }

    fn entries(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let buckets = if self.len == 0 { 0 } else { 1usize << self.k };
        (0..buckets).flat_map(move |b| {
            let range = self.bucket_range(b);
            range.map(move |i| {
                (
                    (b as u32) << 8 | u32::from(self.fingerprints[i]),
                    read_u32_le(self.numbers, i),
                )
            })
        })
    }
}

/// Merge sorted, unique `old` shard entries with sorted, unique `new` entries.
fn merge_shard_entries(old: ShardView<'_>, new: &[(u32, u32)], out: &mut Vec<(u32, u32)>) {
    out.clear();
    out.reserve(old.len + new.len());
    let mut new = new.iter().copied().peekable();
    for e in old.entries() {
        while let Some(n) = new.next_if(|&n| n <= e) {
            if n < e {
                out.push(n);
            }
        }
        out.push(e);
    }
    out.extend(new);
}

/// Encode one sorted shard `(code, number)` slice into `offsets`,
/// `fingerprints` and `numbers` byte buffers.
fn encode_shard(
    k: u32,
    entries: &[(u32, u32)],
    off_buf: &mut Vec<u8>,
    fp_buf: &mut Vec<u8>,
    num_buf: &mut Vec<u8>,
) {
    let buckets = 1usize << k;
    off_buf.clear();
    off_buf.reserve((buckets + 1) * 4);
    fp_buf.clear();
    fp_buf.reserve(entries.len());
    num_buf.clear();
    num_buf.reserve(entries.len() * 4);

    off_buf.extend_from_slice(&0u32.to_le_bytes());
    let mut written_buckets = 1usize;
    for (i, &(c, number)) in entries.iter().enumerate() {
        let bucket = (c >> 8) as usize;
        let idx_bytes = (i as u32).to_le_bytes();
        while written_buckets <= bucket {
            off_buf.extend_from_slice(&idx_bytes);
            written_buckets += 1;
        }
        fp_buf.push(c as u8);
        num_buf.extend_from_slice(&number.to_le_bytes());
    }
    let len_bytes = (entries.len() as u32).to_le_bytes();
    while written_buckets <= buckets {
        off_buf.extend_from_slice(&len_bytes);
        written_buckets += 1;
    }
}

/// All 256 shards backed by [`ShardData`].
struct Shards {
    k: u32,
    blocks: usize,
    spans: Box<[ShardSpan; SHARDS]>,
    data: ShardData,
}

impl Shards {
    fn empty(k: u32) -> Self {
        Self {
            k,
            blocks: 0,
            spans: Box::new([ShardSpan::default(); SHARDS]),
            data: ShardData::Empty,
        }
    }

    #[cfg(test)]
    fn is_mapped(&self) -> bool {
        matches!(self.data, ShardData::Mapped(_))
    }

    #[inline]
    fn shard(&self, s: usize) -> ShardView<'_> {
        let Some(bytes) = self.data.as_slice() else {
            return ShardView::empty(self.k);
        };
        let span = self.spans[s];
        let offsets_bytes = ((1usize << self.k) + 1) * 4;
        let fp_start = span.pos + offsets_bytes;
        let num_start = fp_start + span.len;
        let num_end = num_start + span.len * 4;
        ShardView {
            k: self.k,
            len: span.len,
            offsets: &bytes[span.pos..fp_start],
            fingerprints: &bytes[fp_start..num_start],
            numbers: &bytes[num_start..num_end],
        }
    }

    /// Raw serialized bytes of shard `s` (`offsets || fingerprints || numbers`),
    /// when `self` already holds an `LFBIDX01` image.
    #[inline]
    fn raw_shard(&self, s: usize) -> Option<(&[u8], usize)> {
        let bytes = self.data.as_slice()?;
        let span = self.spans[s];
        let end = span.pos + span.byte_len(self.k);
        Some((&bytes[span.pos..end], span.len))
    }

    fn candidates(&self, p: u64, out: &mut Vec<u64>) {
        self.shard(shard_of(p)).candidates(p, out);
    }
}

/// Blocks indexed since the last merge.
#[derive(Default)]
struct Recent {
    /// The hash prefix and number of each block.
    new: BTreeSet<(u64, u32)>,
    /// The entries a merge is moving into the shards.
    merging: Arc<BTreeSet<(u64, u32)>>,
    /// The block last noted in `new`.
    last: Option<(u32, H256)>,
}

/// Where the hashes of the canonical blocks are: CF `3`, or the block files
/// of a schema v4 archive.
pub(super) trait BlockHashes: Sync {
    /// The newest block.
    fn last(&self) -> Result<Option<(u64, H256)>, Error>;
    /// The hash of block `number`.
    fn hash(&self, number: u64) -> Result<Option<H256>, Error>;
    /// The blocks in `[from, to)`, in order. Of each hash only the first 8
    /// bytes need to be right: the index is built from those.
    fn scan(
        &self,
        from: u64,
        to: u64,
        f: &mut dyn FnMut(u64, H256) -> Result<(), Error>,
    ) -> Result<(), Error>;
}

impl BlockHashes for DB {
    fn last(&self) -> Result<Option<(u64, H256)>, Error> {
        last_block(self)
    }

    fn hash(&self, number: u64) -> Result<Option<H256>, Error> {
        let cf = self
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        Ok(self
            .get_pinned_cf(cf, encode_block_num(number))?
            .map(|hash| H256::from_slice(&hash)))
    }

    fn scan(
        &self,
        from: u64,
        to: u64,
        f: &mut dyn FnMut(u64, H256) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let cf = self
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        let mut opts = scan_options();
        opts.set_iterate_lower_bound(encode_block_num(from));
        if to != u64::MAX {
            opts.set_iterate_upper_bound(encode_block_num(to));
        }
        for item in self.iterator_cf_opt(cf, opts, IteratorMode::Start) {
            let (number, hash) = item?;
            f(block_number(&number), H256::from_slice(&hash))?;
        }
        Ok(())
    }
}

impl BlockHashes for super::v4::Store {
    fn last(&self) -> Result<Option<(u64, H256)>, Error> {
        // The head, or the last block below it that has a hash: a block
        // written with its versions only has none.
        let Some(head) = self.head() else {
            return Ok(None);
        };
        let mut to = head + 1;
        while to > 0 {
            let from = to.saturating_sub(4096);
            let mut last = None;
            self.scan_block_prefixes(from, to, &mut |number, _| {
                last = Some(number);
                Ok(())
            })?;
            if let Some(number) = last {
                if let Some(hash) = self.block_hash(number)? {
                    return Ok(Some((number, H256::from(hash))));
                }
            }
            to = from;
        }
        Ok(None)
    }

    fn hash(&self, number: u64) -> Result<Option<H256>, Error> {
        Ok(self.block_hash(number)?.map(H256::from))
    }

    fn scan(
        &self,
        from: u64,
        to: u64,
        f: &mut dyn FnMut(u64, H256) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // The block files keep the first 8 bytes of each hash.
        self.scan_block_prefixes(from, to, &mut |number, prefix| {
            let mut hash = H256::ZERO;
            hash.0[..8].copy_from_slice(&prefix.to_be_bytes());
            f(number, hash)
        })
    }
}

struct IndexState {
    shards: ArcSwap<Shards>,
    recent: RwLock<Recent>,
    /// The block last saved in `file` (or merged into `shards` when `file` is
    /// `None`). `None` once a block below it, or another block at it, is
    /// written.
    last: Mutex<Option<(u32, H256)>>,
    /// Target `last` of an in-flight background merge, consulted by `note` so
    /// a concurrent rewrite waits for the save and removes `file`.
    pending_last: Mutex<Option<(u32, H256)>>,
    /// Set once `note` removes `file` due to a rewrite below `last`: prevents
    /// later merges in this run from writing pre-rewind shard entries back to
    /// disk before the next open rebuilds cleanly.
    rewritten: AtomicBool,
    next_merge_at: AtomicUsize,
    /// Where merges save and mmap the index.
    file: Option<PathBuf>,
}

impl IndexState {
    fn run_merge(
        &self,
        batch: Arc<BTreeSet<(u64, u32)>>,
        batch_last: Option<(u32, H256)>,
        save_to_disk: bool,
    ) {
        let old = self.shards.load_full();
        let effective_last = batch_last.or_else(|| *self.last.lock().unwrap());
        let Some(target_last) = effective_last else {
            self.recent.write().unwrap().merging = Arc::default();
            *self.pending_last.lock().unwrap() = None;
            return;
        };

        let result = match (&self.file, save_to_disk) {
            (Some(file), true) => merge_to_file(file, &old, &batch, target_last),
            _ => Ok(merge_to_heap(&old, &batch, target_last)),
        };

        match result {
            Ok(new_shards) => {
                if save_to_disk || self.file.is_none() {
                    let mut shard_last = self.last.lock().unwrap();
                    if batch_last.is_some() {
                        *shard_last = batch_last;
                    }
                }
                *self.pending_last.lock().unwrap() = None;
                let mut recent = self.recent.write().unwrap();
                self.shards.store(Arc::new(new_shards));
                recent.merging = Arc::default();
                self.next_merge_at.store(MERGE_AT, Ordering::Relaxed);
            }
            Err(e) => {
                warn!(target: "rocksdb", error = %e, "saving the archive block index failed");
                *self.pending_last.lock().unwrap() = None;
                let mut recent = self.recent.write().unwrap();
                for &item in batch.iter() {
                    recent.new.insert(item);
                }
                if recent.last.is_none() {
                    recent.last = batch_last;
                }
                recent.merging = Arc::default();
                let backoff = recent.new.len().saturating_add(MERGE_AT);
                self.next_merge_at.store(backoff, Ordering::Relaxed);
            }
        }
    }
}

pub(super) struct BlockIndex {
    state: Arc<IndexState>,
    /// Held while initiating a merge or checking for rewrites in `note`.
    merge: Mutex<()>,
    /// The merge-and-save running in the background.
    saving: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for BlockIndex {
    fn drop(&mut self) {
        // Before the database, and its lock, when an open fails.
        self.wait_saved();
    }
}

impl Debug for BlockIndex {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockIndex")
            .field("k", &self.k())
            .field("last", &*self.state.last.lock().unwrap())
            .finish()
    }
}

impl BlockIndex {
    fn new(shards: Shards, last: Option<(u32, H256)>, file: Option<PathBuf>) -> Self {
        Self {
            state: Arc::new(IndexState {
                shards: ArcSwap::from_pointee(shards),
                recent: RwLock::default(),
                last: Mutex::new(last),
                pending_last: Mutex::new(None),
                rewritten: AtomicBool::new(false),
                next_merge_at: AtomicUsize::new(MERGE_AT),
                file,
            }),
            merge: Mutex::new(()),
            saving: Mutex::new(None),
        }
    }

    /// The index of the archive in `dir`: mapped from its file and completed
    /// from CF `3` / `blocks.pfx`, or rebuilt and mapped.
    pub(super) fn open(db: &(impl BlockHashes + ?Sized), dir: &Path) -> Result<Self, Error> {
        cleanup_stale_spill_files(dir);
        let start = Instant::now();
        let file = dir.join(FILE);
        let blocks = db.last()?.map_or(0, |(number, _)| number + 1);
        let loaded = match load(&file) {
            Ok(Some((shards, last))) => {
                if db.hash(u64::from(last.0))? != Some(last.1) {
                    warn!(target: "rocksdb", last = last.0, "archive block index file ends at a block CF 3 no longer has, rebuilding");
                    None
                } else if shards.k + 1 < bucket_bits(blocks) {
                    warn!(target: "rocksdb", k = shards.k, blocks, "archive block index file has too few buckets, rebuilding");
                    None
                } else {
                    Some(Self::new(shards, Some(last), Some(file)))
                }
            }
            Ok(None) => None,
            Err(e) => {
                warn!(target: "rocksdb", error = %e, "archive block index file is unreadable, rebuilding");
                None
            }
        };
        match loaded {
            Some(index) => {
                let from = u64::from(index.state.last.lock().unwrap().unwrap().0) + 1;
                let tail = index.index_from(db, from)?;
                info!(target: "rocksdb", blocks, tail, secs = start.elapsed().as_secs(),
                    "archive block index loaded");
                Ok(index)
            }
            None => Self::rebuild(db, dir),
        }
    }

    /// Build the index of the archive in `dir`, save it to [`FILE`] and map it
    /// read-only. The move from CF `2` uses this too: a file left by a failed
    /// move is not kept up to date while the archive runs on CF `2`.
    pub(super) fn rebuild(db: &(impl BlockHashes + ?Sized), dir: &Path) -> Result<Self, Error> {
        cleanup_stale_spill_files(dir);
        let start = Instant::now();
        let file = dir.join(FILE);
        let index = Self::build_inner(db, Some(&file))?;
        info!(target: "rocksdb", blocks = index.len(), secs = start.elapsed().as_secs(),
            "archive block index built");
        Ok(index)
    }

    /// Index every canonical block in memory (used by offline conversion
    /// before `save_to` chooses the destination path).
    pub(super) fn build(db: &(impl BlockHashes + ?Sized)) -> Result<Self, Error> {
        Self::build_inner(db, None)
    }

    fn build_inner(db: &(impl BlockHashes + ?Sized), file: Option<&Path>) -> Result<Self, Error> {
        let last = db.last()?;
        let blocks = last.map_or(0, |(number, _)| number + 1);
        let k = bucket_bits(blocks);
        let Some((last_number, last_hash)) = last else {
            return Ok(Self::new(
                Shards::empty(k),
                None,
                file.map(Path::to_path_buf),
            ));
        };
        let (last_hash, last_u32) = entry(&last_hash, last_number)?;
        let last = (last_u32, last_hash);
        if let Some(path) = file {
            if blocks >= PARTITIONED_REBUILD_MIN_BLOCKS {
                return Self::build_inner_partitioned(db, path, blocks, k, last);
            }
        }
        let per = blocks.div_ceil(SCAN_THREADS as u64).max(1);
        // Entries by scanning thread, then by shard.
        let mut scanned = std::thread::scope(|s| {
            let scans: Vec<_> = (0..SCAN_THREADS as u64)
                .map(|i| {
                    s.spawn(move || -> Result<Vec<Vec<(u32, u32)>>, Error> {
                        let mut shards = vec![Vec::new(); SHARDS];
                        db.scan(i * per, (i + 1) * per, &mut |number, hash| {
                            let (hash, number) = entry(&hash, number)?;
                            let p = prefix(&hash);
                            shards[shard_of(p)].push((code(p, k), number));
                            Ok(())
                        })?;
                        Ok(shards)
                    })
                })
                .collect();
            scans
                .into_iter()
                .map(|scan| scan.join().unwrap())
                .collect::<Result<Vec<_>, Error>>()
        })?;
        let mut by_shard: Vec<Vec<Vec<(u32, u32)>>> = (0..SHARDS)
            .map(|s| {
                scanned
                    .iter_mut()
                    .map(|t| std::mem::take(&mut t[s]))
                    .collect()
            })
            .collect();
        drop(scanned);

        // Sort `SCAN_THREADS` shards per batch and stream them directly to the
        // destination sink, freeing each batch's vectors before sorting the
        // next so peak memory never holds both `scanned` and 256 built shards.
        let mut sink = match file {
            Some(path) => IndexSink::new_file(path, k)?,
            None => IndexSink::new_heap(k),
        };
        for (chunk_idx, chunk) in by_shard.chunks_mut(SCAN_THREADS).enumerate() {
            let sorted_batch: Vec<Vec<(u32, u32)>> = std::thread::scope(|s| {
                let workers: Vec<_> = chunk
                    .iter_mut()
                    .map(|parts| {
                        s.spawn(move || {
                            let total: usize = parts.iter().map(Vec::len).sum();
                            let mut entries = Vec::with_capacity(total);
                            for mut part in std::mem::take(parts) {
                                entries.append(&mut part);
                            }
                            entries.sort_unstable();
                            entries.dedup();
                            entries
                        })
                    })
                    .collect();
                workers.into_iter().map(|w| w.join().unwrap()).collect()
            });
            let base_shard = chunk_idx * SCAN_THREADS;
            for (offset, entries) in sorted_batch.into_iter().enumerate() {
                sink.write_shard(base_shard + offset, &entries)?;
            }
        }
        let shards = sink.finish(last)?;
        Ok(Self::new(shards, Some(last), file.map(Path::to_path_buf)))
    }

    /// Bounded-memory rebuild that spills fixed-size per-shard chunks to a
    /// single temporary file during the scan pass, then loads, sorts, deduplicates,
    /// and streams shards in small batches of [`PARTITIONED_SORT_BATCH`].
    fn build_inner_partitioned(
        db: &(impl BlockHashes + ?Sized),
        path: &Path,
        blocks: u64,
        k: u32,
        last: (u32, H256),
    ) -> Result<Self, Error> {
        Self::build_inner_partitioned_with_flush(db, path, blocks, k, last, SPILL_FLUSH_ENTRIES)
    }

    fn build_inner_partitioned_with_flush(
        db: &(impl BlockHashes + ?Sized),
        path: &Path,
        blocks: u64,
        k: u32,
        last: (u32, H256),
        spill_flush_entries: usize,
    ) -> Result<Self, Error> {
        let spill_flush_entries = spill_flush_entries.max(1);
        let pid = std::process::id();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(FILE);
        let (runs_file, tmp_runs_path) = loop {
            let seq = SPILL_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = path.with_file_name(format!("{file_name}.runs.tmp.{pid}.{seq}"));
            match OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&candidate)
            {
                Ok(file) => break (file, candidate),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let runs_guard = TempFileGuard(tmp_runs_path);

        let write_offset = AtomicU64::new(0);
        let synced_offset = AtomicU64::new(0);
        let total_spilled = AtomicU64::new(0);
        let shard_chunks: Vec<Mutex<Vec<(u64, u32, u32)>>> =
            (0..SHARDS).map(|_| Mutex::new(Vec::new())).collect();

        let per = blocks.div_ceil(SCAN_THREADS as u64).max(1);
        std::thread::scope(|s| -> Result<(), Error> {
            let scans: Vec<_> = (0..SCAN_THREADS as u64)
                .map(|i| {
                    let runs_file = &runs_file;
                    let write_offset = &write_offset;
                    let synced_offset = &synced_offset;
                    let shard_chunks = &shard_chunks;
                    let total_spilled = &total_spilled;
                    s.spawn(move || -> Result<(), Error> {
                        let mut local: Vec<Vec<(u32, u32)>> = (0..SHARDS)
                            .map(|_| Vec::with_capacity(spill_flush_entries))
                            .collect();
                        let mut raw_buf = Vec::with_capacity(spill_flush_entries * 8);
                        db.scan(i * per, (i + 1) * per, &mut |number, hash| {
                            let (hash, number) = entry(&hash, number)?;
                            let p = prefix(&hash);
                            let shard_idx = shard_of(p);
                            local[shard_idx].push((code(p, k), number));
                            if local[shard_idx].len() == spill_flush_entries {
                                flush_shard_buf(
                                    shard_idx,
                                    &mut local[shard_idx],
                                    &mut raw_buf,
                                    runs_file,
                                    write_offset,
                                    synced_offset,
                                    shard_chunks,
                                    total_spilled,
                                )?;
                            }
                            Ok(())
                        })?;
                        for (shard_idx, entries) in local.iter_mut().enumerate() {
                            flush_shard_buf(
                                shard_idx,
                                entries,
                                &mut raw_buf,
                                runs_file,
                                write_offset,
                                synced_offset,
                                shard_chunks,
                                total_spilled,
                            )?;
                        }
                        Ok(())
                    })
                })
                .collect();
            let mut first_err = None;
            for scan in scans {
                if let Err(e) = scan.join().unwrap() {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
            if let Some(e) = first_err {
                return Err(e);
            }
            Ok(())
        })?;

        runs_file.sync_data()?;
        fadvise_dontneed(&runs_file);

        let mut sink = IndexSink::new_file(path, k)?;
        let build_res: Result<u64, Error> = (|| {
            let mut total_read = 0u64;
            for base_shard in (0..SHARDS).step_by(PARTITIONED_SORT_BATCH) {
                let end_shard = (base_shard + PARTITIONED_SORT_BATCH).min(SHARDS);
                let sorted_batch: Vec<(Vec<(u32, u32)>, usize)> = std::thread::scope(
                    |scope| -> Result<Vec<(Vec<(u32, u32)>, usize)>, Error> {
                    let workers: Vec<_> = (base_shard..end_shard)
                        .map(|s| {
                            let runs_file = &runs_file;
                            let chunks = std::mem::take(&mut *shard_chunks[s].lock().unwrap());
                            scope.spawn(move || -> Result<(Vec<(u32, u32)>, usize), Error> {
                                let total_entries: usize = chunks
                                    .iter()
                                    .try_fold(0usize, |acc, &(_, cnt, _)| {
                                        acc.checked_add(cnt as usize)
                                    })
                                    .ok_or_else(|| {
                                        Error::UnSupported(
                                            "archive block index shard count overflows usize"
                                                .into(),
                                        )
                                    })?;
                                let mut entries = Vec::with_capacity(total_entries);
                                let mut byte_buf = Vec::new();
                                for (off, cnt, expected_crc) in chunks {
                                    let byte_len = (cnt as usize) * 8;
                                    if byte_buf.len() < byte_len {
                                        byte_buf.resize(byte_len, 0);
                                    }
                                    read_exact_at(runs_file, &mut byte_buf[..byte_len], off)?;
                                    if crc32fast::hash(&byte_buf[..byte_len]) != expected_crc {
                                        return Err(Error::UnSupported(format!(
                                            "archive block index shard {s}: corrupt spill chunk at offset {off}"
                                        )));
                                    }
                                    for rec in byte_buf[..byte_len].chunks_exact(8) {
                                        let c =
                                            u32::from_le_bytes(rec[0..4].try_into().unwrap());
                                        let number =
                                            u32::from_le_bytes(rec[4..8].try_into().unwrap());
                                        entries.push((c, number));
                                    }
                                }
                                if entries.len() != total_entries {
                                    return Err(Error::UnSupported(format!(
                                        "archive block index shard {s}: read {} of {total_entries} spilled entries",
                                        entries.len()
                                    )));
                                }
                                entries.sort_unstable();
                                entries.dedup();
                                Ok((entries, total_entries))
                            })
                        })
                        .collect();
                    let mut batch = Vec::with_capacity(workers.len());
                    let mut first_err = None;
                    for w in workers {
                        match w.join().unwrap() {
                            Ok(item) => batch.push(item),
                            Err(e) if first_err.is_none() => first_err = Some(e),
                            Err(_) => {}
                        }
                    }
                    if let Some(e) = first_err {
                        return Err(e);
                    }
                    Ok(batch)
                })?;

                for (offset, (entries, raw_cnt)) in sorted_batch.into_iter().enumerate() {
                    total_read += raw_cnt as u64;
                    sink.write_shard(base_shard + offset, &entries)?;
                }
            }
            Ok(total_read)
        })();

        let total_read = match build_res {
            Ok(n) => n,
            Err(e) => {
                if let SinkTarget::File { tmp_path, .. } = &sink.target {
                    let _ = std::fs::remove_file(tmp_path);
                }
                return Err(e);
            }
        };
        let expected_spilled = total_spilled.load(Ordering::Relaxed);
        if total_read != expected_spilled {
            if let SinkTarget::File { tmp_path, .. } = &sink.target {
                let _ = std::fs::remove_file(tmp_path);
            }
            return Err(Error::UnSupported(format!(
                "archive block index partitioned rebuild read {total_read} of {expected_spilled} spilled entries"
            )));
        }

        drop(runs_file);
        drop(runs_guard);
        let shards = sink.finish(last)?;
        Ok(Self::new(shards, Some(last), Some(path.to_path_buf())))
    }

    /// Index the blocks of CF `3` / `blocks.pfx` from `from` on; returns how
    /// many.
    fn index_from(&self, db: &(impl BlockHashes + ?Sized), from: u64) -> Result<usize, Error> {
        let mut blocks = 0;
        let mut batch = Vec::new();
        // The last block of a batch is remembered with its whole hash.
        let whole = |batch: &mut Vec<(H256, u32)>| -> Result<(), Error> {
            if let Some(last) = batch.last_mut() {
                last.0 = db.hash(u64::from(last.1))?.ok_or_else(|| {
                    Error::UnSupported(format!("block {} is gone while it is indexed", last.1))
                })?;
            }
            Ok(())
        };
        db.scan(from, u64::MAX, &mut |number, hash| {
            batch.push(entry(&hash, number)?);
            if batch.len() == STARTUP_MERGE_AT {
                blocks += batch.len();
                whole(&mut batch)?;
                self.note(&batch)?;
                batch.clear();
                self.merge_sync(false);
            }
            Ok(())
        })?;
        blocks += batch.len();
        whole(&mut batch)?;
        self.note(&batch)?;
        if blocks >= MERGE_AT {
            self.merge_sync(true);
        }
        Ok(blocks)
    }

    /// The numbers that may hold the block `hash`.
    pub(super) fn candidates(&self, hash: &H256) -> Vec<u64> {
        let p = prefix(hash);
        let mut numbers = Vec::new();
        let (shards, from) = {
            let recent = self.state.recent.read().unwrap();
            for set in [&recent.new, &*recent.merging] {
                numbers.extend(
                    set.range((p, 0)..=(p, u32::MAX))
                        .map(|&(_, n)| u64::from(n)),
                );
            }
            (self.state.shards.load_full(), numbers.len())
        };
        shards.candidates(p, &mut numbers);
        // Deduplicate if `recent` also held a recommitted block already in `shards`.
        if from > 0 {
            numbers.sort_unstable();
            numbers.dedup();
        }
        numbers
    }

    /// Whether block `number` may be `hash`.
    fn contains(&self, hash: &H256, number: u64) -> bool {
        self.candidates(hash).contains(&number)
    }

    /// Blocks indexed.
    fn len(&self) -> usize {
        let recent = self.state.recent.read().unwrap();
        self.state.shards.load().blocks + recent.merging.len() + recent.new.len()
    }

    /// Index blocks about to be committed. The record carries its hash, so
    /// an entry ahead of its write only misses.
    pub(super) fn note(&self, blocks: &[(H256, u32)]) -> Result<(), Error> {
        let Some(lowest) = blocks.iter().map(|&(_, number)| number).min() else {
            return Ok(());
        };
        // No merge starts or saves a snapshot without these blocks once the
        // rewrite check below has passed.
        let _merge = self.merge.lock().unwrap();
        let rewrites_saved = |saved: Option<(u32, H256)>| {
            saved.is_some_and(|(last, last_hash)| {
                blocks
                    .iter()
                    .any(|&(hash, number)| number < last || (number == last && hash != last_hash))
            })
        };
        // On its first commit after an open the state tree writes the head
        // it opened on again, unchanged; that keeps the file. Normal forward
        // commits (`number > last`) never wait on an in-flight background save.
        let has_rewrite = rewrites_saved(*self.state.pending_last.lock().unwrap())
            || rewrites_saved(*self.state.last.lock().unwrap());
        if has_rewrite {
            // Blocks the file covers are rewritten (after a head-only
            // rewind), while CF 3 may still hold its last one: drop it before
            // the write. `last` stays until the file is gone, so a failed
            // drop is retried.
            self.wait_saved();
            if rewrites_saved(*self.state.last.lock().unwrap()) {
                if let Some(file) = &self.state.file {
                    match std::fs::remove_file(file) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                        _ => {}
                    }
                    if let Some(dir) = file.parent() {
                        File::open(dir)?.sync_all()?;
                    }
                    warn!(target: "rocksdb", block = lowest, "archive block rewritten below the saved index, file dropped");
                }
                self.state.rewritten.store(true, Ordering::Release);
                *self.state.last.lock().unwrap() = None;
            }
        }
        let mut recent = self.state.recent.write().unwrap();
        for &(hash, number) in blocks {
            recent.new.insert((prefix(&hash), number));
            recent.last = Some((number, hash));
        }
        Ok(())
    }

    /// After a commit: merge the new blocks into [`FILE`] and re-mmap it in
    /// the background once enough have accumulated.
    pub(super) fn committed(&self) {
        let threshold = self.state.next_merge_at.load(Ordering::Relaxed);
        if self.state.recent.read().unwrap().new.len() >= threshold {
            self.merge_background();
        }
    }

    /// Bucket bits of the shards.
    fn k(&self) -> u32 {
        self.state.shards.load().k
    }

    fn merge_background(&self) {
        let _merge = self.merge.lock().unwrap();
        self.wait_saved();
        if self.state.rewritten.load(Ordering::Acquire) && self.state.file.is_some() {
            let len = self.state.recent.read().unwrap().new.len();
            self.state
                .next_merge_at
                .store(len.saturating_add(MERGE_AT), Ordering::Relaxed);
            return;
        }
        let (batch, batch_last) = {
            let mut recent = self.state.recent.write().unwrap();
            if recent.new.len() < self.state.next_merge_at.load(Ordering::Relaxed) {
                return;
            }
            let batch = Arc::new(std::mem::take(&mut recent.new));
            recent.merging = batch.clone();
            (batch, recent.last.take())
        };
        *self.state.pending_last.lock().unwrap() = batch_last;
        let state = self.state.clone();
        *self.saving.lock().unwrap() = Some(std::thread::spawn(move || {
            state.run_merge(batch, batch_last, true);
        }));
    }

    /// Synchronously merge `recent.new` into `shards` (saving & mapping [`FILE`]
    /// when `save_after` and `file` are set).
    fn merge_sync(&self, save_after: bool) {
        let _merge = self.merge.lock().unwrap();
        self.wait_saved();
        let save_to_disk = save_after && !self.state.rewritten.load(Ordering::Acquire);
        let (batch, batch_last) = {
            let mut recent = self.state.recent.write().unwrap();
            if recent.new.is_empty() {
                return;
            }
            let batch = Arc::new(std::mem::take(&mut recent.new));
            recent.merging = batch.clone();
            (batch, recent.last.take())
        };
        // If `file` is configured, always stream to `file` rather than
        // materializing a multi-GiB heap copy during intermediate startup
        // batches (unless a post-rewind rewrite disabled saving).
        let use_disk = (save_to_disk || self.state.file.is_some())
            && !self.state.rewritten.load(Ordering::Acquire);
        self.state.run_merge(batch, batch_last, use_disk);
    }

    /// Wait for the merge-and-save running in the background, if any.
    pub(super) fn wait_saved(&self) {
        if let Some(saving) = self.saving.lock().unwrap().take() {
            let _ = saving.join();
        }
    }

    /// Save the index to `file`, for an archive that has its blocks.
    pub(super) fn save_to(&self, file: &Path) -> Result<(), Error> {
        self.wait_saved();
        let shards = self.state.shards.load_full();
        let (batch, recent_last) = {
            let recent = self.state.recent.read().unwrap();
            (recent.new.clone(), recent.last)
        };
        let eff_last = recent_last.or_else(|| *self.state.last.lock().unwrap());
        let Some(last) = eff_last else {
            return Ok(());
        };
        let _ = merge_to_file(file, &shards, &batch, last)?;
        Ok(())
    }
}

/// The newest block of CF `3`.
fn last_block(db: &DB) -> Result<Option<(u64, H256)>, Error> {
    let cf = db
        .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
        .unwrap();
    db.iterator_cf(cf, IteratorMode::End)
        .next()
        .map(|item| {
            let (number, hash) = item?;
            Ok((block_number(&number), H256::from_slice(&hash)))
        })
        .transpose()
}

fn encode_header(k: u32, blocks: usize, last: (u32, H256)) -> [u8; HEADER_BYTES] {
    let mut header = [0u8; HEADER_BYTES];
    header[0..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&k.to_le_bytes());
    header[16..24].copy_from_slice(&(blocks as u64).to_le_bytes());
    header[24..32].copy_from_slice(&u64::from(last.0).to_le_bytes());
    header[32..64].copy_from_slice(last.1.as_slice());
    header
}

fn expected_file_len(k: u32, blocks: usize) -> Option<usize> {
    let per_shard_offsets = ((1usize.checked_shl(k)?) + 1).checked_mul(4)?;
    let all_offsets = SHARDS.checked_mul(per_shard_offsets)?;
    let all_entries = blocks.checked_mul(5)?;
    HEADER_BYTES
        .checked_add(all_offsets)?
        .checked_add(all_entries)?
        .checked_add(CRC_BYTES)
}

/// Streaming serializer for `LFBIDX01` shard images, targeting either an
/// atomic file write + read-only `Mmap` or an in-memory `Box<[u8]>`.
struct IndexSink {
    k: u32,
    pos: usize,
    total_blocks: usize,
    spans: Box<[ShardSpan; SHARDS]>,
    body_crc: crc32fast::Hasher,
    off_buf: Vec<u8>,
    fp_buf: Vec<u8>,
    num_buf: Vec<u8>,
    target: SinkTarget,
}

enum SinkTarget {
    File {
        final_path: PathBuf,
        tmp_path: PathBuf,
        writer: BufWriter<File>,
        synced: usize,
    },
    Heap(Vec<u8>),
}

impl IndexSink {
    fn new_file(path: &Path, k: u32) -> Result<Self, Error> {
        let tmp_path = path.with_extension("tmp");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(8 << 20, file);
        // Reserve space for the 64-byte header, filled in once `total_blocks`
        // is known after deduplicating all 256 shards.
        writer.write_all(&[0u8; HEADER_BYTES])?;
        Ok(Self {
            k,
            pos: HEADER_BYTES,
            total_blocks: 0,
            spans: Box::new([ShardSpan::default(); SHARDS]),
            body_crc: crc32fast::Hasher::new(),
            off_buf: Vec::new(),
            fp_buf: Vec::new(),
            num_buf: Vec::new(),
            target: SinkTarget::File {
                final_path: path.to_path_buf(),
                tmp_path,
                writer,
                synced: 0,
            },
        })
    }

    fn new_heap(k: u32) -> Self {
        let mut buf = Vec::new();
        buf.resize(HEADER_BYTES, 0);
        Self {
            k,
            pos: HEADER_BYTES,
            total_blocks: 0,
            spans: Box::new([ShardSpan::default(); SHARDS]),
            body_crc: crc32fast::Hasher::new(),
            off_buf: Vec::new(),
            fp_buf: Vec::new(),
            num_buf: Vec::new(),
            target: SinkTarget::Heap(buf),
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.body_crc.update(bytes);
        self.pos += bytes.len();
        match &mut self.target {
            SinkTarget::File { writer, synced, .. } => {
                writer.write_all(bytes)?;
                if self.pos - *synced >= WRITE_SYNC_BYTES {
                    writer.flush()?;
                    let f = writer.get_ref();
                    f.sync_data()?;
                    fadvise_dontneed(f);
                    *synced = self.pos;
                }
            }
            SinkTarget::Heap(buf) => buf.extend_from_slice(bytes),
        }
        Ok(())
    }

    fn write_shard(&mut self, shard: usize, entries: &[(u32, u32)]) -> Result<(), Error> {
        self.spans[shard] = ShardSpan {
            pos: self.pos,
            len: entries.len(),
        };
        self.total_blocks += entries.len();
        encode_shard(
            self.k,
            entries,
            &mut self.off_buf,
            &mut self.fp_buf,
            &mut self.num_buf,
        );
        let off = std::mem::take(&mut self.off_buf);
        let fp = std::mem::take(&mut self.fp_buf);
        let num = std::mem::take(&mut self.num_buf);
        let res = self
            .write_bytes(&off)
            .and_then(|()| self.write_bytes(&fp))
            .and_then(|()| self.write_bytes(&num));
        self.off_buf = off;
        self.fp_buf = fp;
        self.num_buf = num;
        res
    }

    fn copy_raw_shard(&mut self, shard: usize, len: usize, raw: &[u8]) -> Result<(), Error> {
        self.spans[shard] = ShardSpan { pos: self.pos, len };
        self.total_blocks += len;
        self.write_bytes(raw)
    }

    fn finish(self, last: (u32, H256)) -> Result<Shards, Error> {
        let header = encode_header(self.k, self.total_blocks, last);
        let mut crc_hasher = crc32fast::Hasher::new();
        crc_hasher.update(&header);
        crc_hasher.combine(&self.body_crc);
        let crc = crc_hasher.finalize();

        match self.target {
            SinkTarget::File {
                final_path,
                tmp_path,
                writer,
                ..
            } => {
                let start = Instant::now();
                let finish_io = || -> Result<Mmap, Error> {
                    let file = writer.into_inner().map_err(|e| e.into_error())?;
                    file.write_all_at(&header, 0)?;
                    file.write_all_at(&crc.to_le_bytes(), self.pos as u64)?;
                    file.sync_all()?;
                    fadvise_dontneed(&file);
                    std::fs::rename(&tmp_path, &final_path)?;
                    if let Some(dir) = final_path.parent() {
                        File::open(dir)?.sync_all()?;
                    }
                    Ok(Mmap::open_file(&file, self.pos + CRC_BYTES, true)?)
                };
                match finish_io() {
                    Ok(mapped) => {
                        info!(
                            target: "rocksdb",
                            blocks = self.total_blocks,
                            last = last.0,
                            secs = start.elapsed().as_secs(),
                            "archive block index saved"
                        );
                        Ok(Shards {
                            k: self.k,
                            blocks: self.total_blocks,
                            spans: self.spans,
                            data: ShardData::Mapped(mapped),
                        })
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        Err(e)
                    }
                }
            }
            SinkTarget::Heap(mut buf) => {
                buf[..HEADER_BYTES].copy_from_slice(&header);
                buf.extend_from_slice(&crc.to_le_bytes());
                Ok(Shards {
                    k: self.k,
                    blocks: self.total_blocks,
                    spans: self.spans,
                    data: ShardData::Heap(buf.into_boxed_slice()),
                })
            }
        }
    }
}

fn stream_merged_shards(
    sink: &mut IndexSink,
    old: &Shards,
    batch: &BTreeSet<(u64, u32)>,
) -> Result<(), Error> {
    let k = old.k;
    let mut entries = batch.iter().peekable();
    let mut merged = Vec::new();
    let mut new_shard = Vec::new();
    for s in 0..SHARDS {
        new_shard.clear();
        new_shard.extend(
            std::iter::from_fn(|| entries.next_if(|(p, _)| shard_of(*p) == s))
                .map(|&(p, n)| (code(p, k), n)),
        );
        if new_shard.is_empty() {
            if let Some((raw, len)) = old.raw_shard(s) {
                sink.copy_raw_shard(s, len, raw)?;
            } else {
                sink.write_shard(s, &[])?;
            }
            continue;
        }
        new_shard.sort_unstable();
        new_shard.dedup();
        merge_shard_entries(old.shard(s), &new_shard, &mut merged);
        sink.write_shard(s, &merged)?;
    }
    Ok(())
}

fn merge_to_file(
    file: &Path,
    old: &Shards,
    batch: &BTreeSet<(u64, u32)>,
    last: (u32, H256),
) -> Result<Shards, Error> {
    let mut sink = IndexSink::new_file(file, old.k)?;
    if let Err(e) = stream_merged_shards(&mut sink, old, batch) {
        if let SinkTarget::File { tmp_path, .. } = &sink.target {
            let _ = std::fs::remove_file(tmp_path);
        }
        return Err(e);
    }
    sink.finish(last)
}

fn merge_to_heap(old: &Shards, batch: &BTreeSet<(u64, u32)>, last: (u32, H256)) -> Shards {
    let mut sink = IndexSink::new_heap(old.k);
    stream_merged_shards(&mut sink, old, batch).expect("in-memory shard merge cannot fail");
    sink.finish(last)
        .expect("in-memory shard finish cannot fail")
}

type Loaded = (Shards, (u32, H256));

/// Map and validate the index saved in `file`, if there is one.
fn load(file: &Path) -> Result<Option<Loaded>, Error> {
    let mut f = match File::open(file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let bad = |what: &str| Error::UnSupported(format!("{}: {what}", file.display()));
    let file_len_u64 = f.metadata()?.len();
    let file_len = usize::try_from(file_len_u64).map_err(|_| bad("index file overflows usize"))?;
    if file_len < HEADER_BYTES + CRC_BYTES {
        return Err(bad("not an archive block index"));
    }

    let mut header = [0u8; HEADER_BYTES];
    f.read_exact(&mut header)?;
    if &header[..8] != MAGIC {
        return Err(bad("not an archive block index"));
    }
    let k = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if k > 24 {
        return Err(bad("bad bucket bits"));
    }
    let blocks_u64 = u64::from_le_bytes(header[16..24].try_into().unwrap());
    let blocks = usize::try_from(blocks_u64).map_err(|_| bad("block count overflows usize"))?;
    let last = u32::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
        .map_err(|_| bad("bad last block"))?;
    let hash = H256::from_slice(&header[32..64]);
    if expected_file_len(k, blocks) != Some(file_len) {
        return Err(bad("checksum mismatch"));
    }

    // Stream CRC32 verification with a small fixed buffer and drop the
    // sequential scan pages afterwards so opening a multi-GiB index does not
    // pin cold buckets in a memory-constrained container's page cache.
    let payload_end = file_len - CRC_BYTES;
    let mut crc_hasher = crc32fast::Hasher::new();
    crc_hasher.update(&header);
    let mut buf = vec![0u8; (8 << 20).min(payload_end.saturating_sub(HEADER_BYTES).max(1))];
    let mut at = HEADER_BYTES;
    while at < payload_end {
        let want = (payload_end - at).min(buf.len());
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            return Err(bad("truncated archive block index"));
        }
        crc_hasher.update(&buf[..n]);
        at += n;
    }
    let mut stored_crc = [0u8; CRC_BYTES];
    f.read_exact(&mut stored_crc)?;
    fadvise_dontneed(&f);
    if crc_hasher.finalize() != u32::from_le_bytes(stored_crc) {
        return Err(bad("checksum mismatch"));
    }
    drop(buf);

    let mapped = Mmap::open_file(&f, file_len, true)?;
    let bytes = mapped.as_slice();
    let offsets_bytes = ((1usize << k) + 1) * 4;
    let mut spans = Box::new([ShardSpan::default(); SHARDS]);
    let mut pos = HEADER_BYTES;
    let mut total_entries = 0usize;
    for span in spans.iter_mut() {
        if pos + offsets_bytes > payload_end {
            return Err(bad("truncated shard offsets"));
        }
        if read_u32_le(&bytes[pos..pos + offsets_bytes], 0) != 0 {
            return Err(bad("non-zero initial bucket offset"));
        }
        let len = read_u32_le(&bytes[pos..pos + offsets_bytes], 1usize << k) as usize;
        total_entries = total_entries
            .checked_add(len)
            .ok_or_else(|| bad("more blocks than its header says"))?;
        if total_entries > blocks {
            return Err(bad("more blocks than its header says"));
        }
        let next_pos = pos
            .checked_add(offsets_bytes)
            .and_then(|p| p.checked_add(len.checked_mul(5)?))
            .ok_or_else(|| bad("shard size overflow"))?;
        if next_pos > payload_end {
            return Err(bad("truncated shard entries"));
        }
        *span = ShardSpan { pos, len };
        pos = next_pos;
    }
    if pos != payload_end || total_entries != blocks {
        return Err(bad("checksum mismatch"));
    }

    Ok(Some((
        Shards {
            k,
            blocks,
            spans,
            data: ShardData::Mapped(mapped),
        },
        (last, hash),
    )))
}

/// Copy the records of the canonical blocks, those `index` holds, from CF `2`
/// of `src` into the empty CF `7` of `dst`, using `tmp` for SST files; returns
/// the records copied. CF `2` is in hash order, so the records are sorted by
/// number in memory chunks, written to SST files, ingested together and merged
/// by one compaction instead of a compaction per chunk. Fails unless every
/// canonical block was copied.
pub(super) fn copy_block_infos(
    src: &DB,
    dst: &DB,
    tmp: &Path,
    index: &BlockIndex,
) -> Result<usize, Error> {
    let start = Instant::now();
    let canonical = index.len();
    let _ = std::fs::remove_dir_all(tmp);
    std::fs::create_dir_all(tmp)?;
    let opts = sst_writer_options();
    let headers = src
        .cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
        .unwrap();
    let mut chunk = Vec::new();
    let mut chunk_bytes = 0;
    let mut files = Vec::new();
    let mut records = 0;
    for item in src.iterator_cf_opt(headers, scan_options(), IteratorMode::Start) {
        let (hash, info) = item?;
        let hash = H256::from_slice(&hash);
        let number = decode_archive_header(&mut &info[..])?.number;
        // Skips fork blocks, which share their number with a canonical one.
        if !index.contains(&hash, number) {
            continue;
        }
        let record = record(hash, &info);
        chunk_bytes += record.len();
        chunk.push((number, record));
        if chunk_bytes >= CHUNK_BYTES {
            records += write_chunk(&opts, tmp, files.len(), &mut chunk, &mut files)?;
            chunk_bytes = 0;
            if files.len() % 16 == 0 {
                info!(target: "rocksdb", records, secs = start.elapsed().as_secs(),
                    "moving block infos: copying");
            }
        }
    }
    if !chunk.is_empty() {
        records += write_chunk(&opts, tmp, files.len(), &mut chunk, &mut files)?;
    }
    if records != canonical {
        return Err(Error::UnSupported(format!(
            "moving block infos: copied {records} of {canonical} canonical blocks"
        )));
    }
    info!(target: "rocksdb", records, files = files.len(), secs = start.elapsed().as_secs(),
        "moving block infos: merging");
    if !files.is_empty() {
        let cf = dst
            .cf_handle(StorageTypeColumn::BlockNumToBlockInfo.to_str())
            .unwrap();
        dst.ingest_external_file_cf_opts(cf, &ingest_external_file_options(), files)?;
        let mut compact = CompactOptions::default();
        // The ingested files have the SST writer's layout, not the CF's
        // filters and index, and may land in the last level. Files this
        // compaction writes there are not rewritten again.
        compact.set_bottommost_level_compaction(BottommostLevelCompaction::ForceOptimized);
        dst.compact_range_cf_opt(cf, None::<&[u8]>, None::<&[u8]>, &compact);
    }
    std::fs::remove_dir_all(tmp)?;
    info!(target: "rocksdb", records, secs = start.elapsed().as_secs(), "moving block infos: copied");
    Ok(records)
}

fn block_number(key: &[u8]) -> u64 {
    U256::from_be_slice(key).try_into().unwrap()
}

fn scan_options() -> ReadOptions {
    let mut opts = ReadOptions::default();
    opts.set_verify_checksums(false);
    opts.fill_cache(false);
    opts.set_readahead_size(8 << 20);
    opts
}

/// Write a chunk sorted by number to a new SST file; returns its records.
fn write_chunk(
    opts: &Options,
    dir: &Path,
    n: usize,
    chunk: &mut Vec<(u64, Vec<u8>)>,
    files: &mut Vec<PathBuf>,
) -> Result<usize, Error> {
    chunk.sort_unstable_by_key(|(number, _)| *number);
    // Two blocks of one number pass the index only when their hashes share
    // a prefix; either record may stay, a lookup checks the hash.
    chunk.dedup_by_key(|(number, _)| *number);
    let path = dir.join(format!("{n:06}.sst"));
    let mut writer = SstFileWriter::create(opts);
    writer.open(&path)?;
    let records = chunk.len();
    for (number, record) in chunk.drain(..) {
        writer.put(key(number), record)?;
    }
    writer.finish()?;
    files.push(path);
    Ok(records)
}

impl DataBaseRef {
    /// The block info of `hash` from CF `7` or v4's `blocks.dat`.
    pub(super) fn read_block_info_by_number(
        &self,
        index: &BlockIndex,
        hash: H256,
    ) -> Result<Option<BlockInfo>, Error> {
        if let Some(store) = &self.v4 {
            for number in index.candidates(&hash) {
                let start = Instant::now();
                let block = store.block(number)?;
                STORAGE_METRICS
                    .read_block_by_number_latency
                    .record(start.elapsed().as_secs_f64());
                if let Some((_, info)) = block.filter(|block| block.0 == hash.0) {
                    return decode_block_info(hash, &info).map(Some);
                }
            }
            return Ok(None);
        }
        let cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockInfo.to_str())
            .unwrap();
        for number in index.candidates(&hash) {
            let start = Instant::now();
            let record = self
                .db
                .get_pinned_cf_opt(cf, key(number), &rocksdb_read_options())?;
            STORAGE_METRICS
                .read_block_by_number_latency
                .record(start.elapsed().as_secs_f64());
            if let Some(record) = record.filter(|r| r.starts_with(hash.as_slice())) {
                return decode_block_info(hash, &record[32..]).map(Some);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::StateDBWrite;

    fn hash(number: u64, fork: bool) -> H256 {
        let mut h = [0u8; 32];
        h[0] = fork as u8;
        h[24..].copy_from_slice(&number.to_be_bytes());
        // Spread the blocks over CF 2, which is in hash order.
        h[1..9].copy_from_slice(&number.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
        H256::from(h)
    }

    fn info(number: u64, fork: bool) -> BlockInfo {
        let raw = RawHeader {
            number,
            extra_data: vec![7u8; 600].into(),
            ..Default::default()
        };
        BlockInfo::new(Block {
            header: Header {
                hash: hash(number, fork),
                inner: raw,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    /// Commit canonical blocks `numbers`, or fork block infos alone.
    fn commit(db: &Arc<DataBaseRef>, numbers: impl IntoIterator<Item = u64>, fork: bool) {
        let mut batch = db.prepare_write_batch().unwrap();
        for number in numbers {
            let info = info(number, fork);
            if !fork {
                db.write_block_hash(&mut batch, number, info.header.hash)
                    .unwrap();
                db.write_latest_block_hash(&mut batch, info.header.hash)
                    .unwrap();
            }
            db.write_block_info(&mut batch, info).unwrap();
        }
        db.commit(batch).unwrap();
    }

    fn columns(dir: &Path) -> Vec<StorageTypeColumn> {
        existing_columns(dir).unwrap()
    }

    fn records(db: &DataBaseRef) -> Vec<u64> {
        let cf = db
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockInfo.to_str())
            .unwrap();
        db.db
            .iterator_cf(cf, IteratorMode::Start)
            .map(|item| u64::from_be_bytes(item.unwrap().0[..].try_into().unwrap()))
            .collect()
    }

    fn assert_reads(db: &DataBaseRef, numbers: impl IntoIterator<Item = u64>) {
        for number in numbers {
            let got = db.read_block_info(hash(number, false)).unwrap();
            assert_eq!(got, Some(info(number, false)), "block {number}");
        }
    }

    fn open(dir: &Path, by_number: bool) -> Arc<DataBaseRef> {
        std::env::set_var("ARCHIVE_BLOCK_INFO_CACHE", "0");
        if by_number {
            std::env::set_var("ARCHIVE_BLOCK_INDEX", "1");
        }
        let db = Arc::new(DataBaseRef::open(dir, 64, false, false));
        std::env::remove_var("ARCHIVE_BLOCK_INDEX");
        std::env::remove_var("ARCHIVE_BLOCK_INFO_CACHE");
        db
    }

    fn temp_dir(name: &str, v3: bool) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "leafage-archive-block-index-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if v3 {
            std::fs::write(dir.join(udt::SCHEMA_FILE), "3").unwrap();
        }
        dir
    }

    /// Opening a database with CF 2 moves its canonical blocks to CF 7, in
    /// several overlapping files, and drops CF 2. Blocks are then written to
    /// and found in CF 7 alone, with or without the variable, and rewind
    /// truncates it.
    #[test]
    fn moves_block_infos_at_open() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("move", true);
        {
            let db = open(&dir, false);
            assert!(db.block_index.is_none());
            commit(&db, 1..=60, false);
            commit(&db, [20, 45], true);
            assert_reads(&db, 1..=60);
        }
        assert!(!columns(&dir).contains(&StorageTypeColumn::BlockNumToBlockInfo));

        let db = open(&dir, true);
        let cols = columns(&dir);
        assert!(cols.contains(&StorageTypeColumn::BlockNumToBlockInfo));
        assert!(!cols.contains(&StorageTypeColumn::BlockHashToBlockInfo));
        assert!(!dir.join(".block_index_tmp").exists());
        assert!(dir.join(FILE).exists());
        assert!(db
            .block_index
            .as_ref()
            .unwrap()
            .state
            .shards
            .load()
            .is_mapped());
        assert_eq!(records(&db), (1..=60).collect::<Vec<_>>());
        assert_reads(&db, 1..=60);
        assert_eq!(db.read_block_info(hash(20, true)).unwrap(), None);
        assert_eq!(db.read_block_info(hash(61, false)).unwrap(), None);
        drop(db);

        let db = open(&dir, false);
        assert!(db
            .block_index
            .as_ref()
            .unwrap()
            .state
            .shards
            .load()
            .is_mapped());
        assert_eq!(db.read_latest_block_num().unwrap(), Some(60));
        // New blocks, merged into the mapped index along the way.
        for number in 61..=75 {
            commit(&db, [number], false);
        }
        db.block_index.as_ref().unwrap().wait_saved();
        assert!(db
            .block_index
            .as_ref()
            .unwrap()
            .state
            .shards
            .load()
            .is_mapped());
        assert!(
            db.block_index
                .as_ref()
                .unwrap()
                .state
                .recent
                .read()
                .unwrap()
                .new
                .len()
                < MERGE_AT
        );
        assert_reads(&db, 1..=75);
        let all: Vec<u64> = db
            .block_info_iter()
            .map(|info| info.unwrap().header.number)
            .collect();
        assert_eq!(all, (1..=75).collect::<Vec<_>>());
        drop(db);

        udt::check_rewind_target(&dir, 50).unwrap();
        assert!(udt::check_rewind_target(&dir, 76).is_err());
        let db = open(&dir, false);
        db.rewind_to(&info(50, false), false).unwrap();
        assert_eq!(records(&db), (1..=50).collect::<Vec<_>>());
        drop(db);
        let db = open(&dir, false);
        assert_reads(&db, 1..=50);
        assert_eq!(db.read_block_info(hash(55, false)).unwrap(), None);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CF 7 left by an interrupted move is dropped, and the move starts
    /// over when asked for.
    #[test]
    fn interrupted_move_starts_over() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("interrupted", false);
        {
            let db = open(&dir, false);
            commit(&db, 1..=10, false);
        }
        {
            let names: Vec<&str> = ARCHIVE_COLUMNS.iter().map(|c| c.to_str()).collect();
            let mut raw = DB::open_cf(&Options::default(), &dir, names).unwrap();
            raw.create_cf("7", &Options::default()).unwrap();
            let cf = raw.cf_handle("7").unwrap();
            raw.put_cf(cf, key(99), b"partial").unwrap();
        }
        let db = open(&dir, false);
        assert!(db.block_index.is_none());
        assert_eq!(columns(&dir), ARCHIVE_COLUMNS.to_vec());
        assert_reads(&db, 1..=10);
        drop(db);

        let db = open(&dir, true);
        assert_eq!(records(&db), (1..=10).collect::<Vec<_>>());
        assert_reads(&db, 1..=10);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A canonical block without its CF 2 record fails the move and keeps
    /// CF 2.
    #[test]
    fn incomplete_copy_keeps_block_hash_cf() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("incomplete", false);
        {
            let db = open(&dir, false);
            commit(&db, 1..=10, false);
            let cf = db.db.cf_handle("2").unwrap();
            db.db.delete_cf(cf, hash(4, false)).unwrap();
        }
        std::env::set_var("ARCHIVE_BLOCK_INDEX", "1");
        let opened = DataBaseRef::open_inner(&dir, 64, false, false, false, false);
        std::env::remove_var("ARCHIVE_BLOCK_INDEX");
        let err = opened.unwrap_err().to_string();
        assert!(err.contains("copied 9 of 10"), "{err}");
        assert!(columns(&dir).contains(&StorageTypeColumn::BlockHashToBlockInfo));
        let db = open(&dir, false);
        assert!(db.block_index.is_none());
        assert_reads(&db, (1..=10).filter(|&n| n != 4));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new database with the variable has no CF 2.
    #[test]
    fn new_database_has_no_block_hash_cf() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("new", false);
        let db = open(&dir, true);
        assert!(!columns(&dir).contains(&StorageTypeColumn::BlockHashToBlockInfo));
        commit(&db, 1..=5, false);
        assert_reads(&db, 1..=5);
        drop(db);

        let db = open(&dir, false);
        assert!(db
            .block_index
            .as_ref()
            .unwrap()
            .state
            .shards
            .load()
            .is_mapped());
        commit(&db, 6..=8, false);
        assert_eq!(records(&db), (1..=8).collect::<Vec<_>>());
        assert_reads(&db, 1..=8);
        let mut batch = db.prepare_write_batch().unwrap();
        assert!(db
            .write_block_info(&mut batch, info(u64::from(u32::MAX) + 1, false))
            .is_err());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An index of `blocks` merged into the shards, with `k` bucket bits.
    fn index_of(k: u32, blocks: &[(H256, u32)]) -> BlockIndex {
        let index = BlockIndex::new(Shards::empty(k), None, None);
        index.note(blocks).unwrap();
        index.merge_sync(false);
        index
    }

    #[test]
    fn candidates_check_the_hash_prefix() {
        let a = H256::repeat_byte(0xaa);
        let mut b = a;
        b.0[31] = 0; // same prefix
        let mut c = a;
        c.0[2] = 0; // same shard and bucket (byte 1), another fingerprint
        let d = H256::repeat_byte(0xcc);
        let index = index_of(8, &[(a, 7), (b, 9), (c, 5), (d, 3)]);
        assert_eq!(index.candidates(&a), vec![7, 9]);
        assert_eq!(index.candidates(&c), vec![5]);
        assert_eq!(index.candidates(&d), vec![3]);
        assert!(index.candidates(&H256::repeat_byte(0x01)).is_empty());
        assert_eq!(index.len(), 4);
        // Noted, then merged.
        index.note(&[(d, 12)]).unwrap();
        assert_eq!(index.candidates(&d), vec![3, 12]);
        index.merge_sync(false);
        assert_eq!(index.candidates(&d), vec![3, 12]);
        assert_eq!(*index.state.last.lock().unwrap(), Some((12, d)));
    }

    /// With the production floor of bucket bits.
    #[test]
    fn candidates_with_16_bucket_bits() {
        let blocks: Vec<(H256, u32)> = (1..=2000).map(|n| (hash(n, false), n as u32)).collect();
        let index = index_of(16, &blocks);
        assert_eq!(index.k(), 16);
        for &(hash, number) in &blocks {
            assert_eq!(index.candidates(&hash), vec![u64::from(number)]);
        }
        let mut other = hash(7, false);
        other.0[3] ^= 1; // same bucket, another fingerprint
        assert!(index.candidates(&other).is_empty());
    }

    #[test]
    fn merge_keeps_entries_sorted_and_unique() {
        let mut off = Vec::new();
        let mut fp = Vec::new();
        let mut num = Vec::new();
        encode_shard(
            2,
            &[(0x002, 4), (0x101, 9), (0x101, 10), (0x3ff, 1)],
            &mut off,
            &mut fp,
            &mut num,
        );
        let offsets: Vec<u32> = (0..5).map(|i| read_u32_le(&off, i)).collect();
        assert_eq!(offsets, vec![0, 1, 3, 3, 4]);
        let view = ShardView {
            k: 2,
            len: 4,
            offsets: &off,
            fingerprints: &fp,
            numbers: &num,
        };
        let mut merged = Vec::new();
        merge_shard_entries(
            view,
            &[(0x001, 7), (0x101, 9), (0x2aa, 2), (0x3ff, 0)],
            &mut merged,
        );
        assert_eq!(
            merged,
            vec![
                (0x001, 7),
                (0x002, 4),
                (0x101, 9),
                (0x101, 10),
                (0x2aa, 2),
                (0x3ff, 0),
                (0x3ff, 1)
            ]
        );
        encode_shard(2, &merged, &mut off, &mut fp, &mut num);
        let merged_offsets: Vec<u32> = (0..5).map(|i| read_u32_le(&off, i)).collect();
        assert_eq!(merged_offsets, vec![0, 2, 4, 5, 7]);
    }

    #[test]
    fn bucket_bits_keep_about_8_blocks_per_bucket() {
        assert_eq!(bucket_bits(0), 0);
        assert_eq!(bucket_bits(2048), 0);
        assert_eq!(bucket_bits(4096), 1);
        assert_eq!(bucket_bits(131_404_228), 16);
        assert_eq!(bucket_bits(520_866_220), 18);
        assert_eq!(bucket_bits(u64::from(u32::MAX) + 1), 21);
    }

    /// The file round-trips via read-only `mmap` (with byte-exact `LFBIDX01`
    /// CRC32 compatibility), and a damaged one fails to load.
    #[test]
    fn file_round_trip() {
        let dir = temp_dir("file", false);
        // 41 entries guarantees non-multiple-of-4 shard lengths across shards,
        // exercising unaligned `numbers` and subsequent shard `offsets` slices.
        let blocks: Vec<(H256, u32)> = (1..=41).map(|n| (hash(n, false), n as u32)).collect();
        let index = index_of(1, &blocks);
        let file = dir.join(FILE);
        index.save_to(&file).unwrap();

        let bytes = std::fs::read(&file).unwrap();
        let mut seq_crc = crc32fast::Hasher::new();
        seq_crc.update(&bytes[..bytes.len() - CRC_BYTES]);
        assert_eq!(
            seq_crc.finalize(),
            u32::from_le_bytes(bytes[bytes.len() - CRC_BYTES..].try_into().unwrap())
        );

        let (shards, last) = load(&file).unwrap().unwrap();
        assert!(shards.is_mapped());
        assert_eq!((shards.k, last), (1, (41, hash(41, false))));
        let loaded = BlockIndex::new(shards, Some(last), None);
        for &(hash, number) in &blocks {
            assert_eq!(loaded.candidates(&hash), index.candidates(&hash));
            assert!(loaded.contains(&hash, u64::from(number)));
        }
        drop(loaded);

        let mut damaged = bytes;
        damaged[100] ^= 1;
        std::fs::write(&file, &damaged).unwrap();
        assert!(load(&file).err().unwrap().to_string().contains("checksum"));
        std::fs::write(&file, &damaged[..damaged.len() - 1]).unwrap();
        assert!(load(&file).is_err());
        std::fs::remove_file(&file).unwrap();
        assert!(load(&file).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An open maps the saved index and indexes the blocks after it; a
    /// damaged file is rebuilt and re-mapped.
    #[test]
    fn open_loads_the_saved_index() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("load", true);
        {
            let db = open(&dir, true);
            // Saved at 4 and 8, in the background.
            for number in 1..=10 {
                commit(&db, [number], false);
            }
        }
        let (shards, last) = load(&dir.join(FILE)).unwrap().unwrap();
        assert!(shards.is_mapped());
        assert_eq!(last, (8, hash(8, false)));
        drop(shards);
        {
            let db = open(&dir, false);
            let index = db.block_index.as_ref().unwrap();
            assert!(index.state.shards.load().is_mapped());
            assert_eq!(*index.state.last.lock().unwrap(), Some((8, hash(8, false))));
            assert_eq!(index.state.recent.read().unwrap().new.len(), 2);
            assert_reads(&db, 1..=10);
        }

        let file = dir.join(FILE);
        let mut bytes = std::fs::read(&file).unwrap();
        let n = bytes.len();
        bytes[n - 1] ^= 1;
        std::fs::write(&file, &bytes).unwrap();
        {
            let db = open(&dir, false);
            let index = db.block_index.as_ref().unwrap();
            assert!(index.state.shards.load().is_mapped());
            assert_eq!(
                *index.state.last.lock().unwrap(),
                Some((10, hash(10, false)))
            );
            assert_reads(&db, 1..=10);
        }
        let (_, last) = load(&file).unwrap().unwrap();
        assert_eq!(last, (10, hash(10, false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Blocks rewritten below the saved index's last one, or another block
    /// at it (after a head-only rewind, CF 3 keeps the higher blocks), drop
    /// the file while keeping the current process's mapping alive, so the next
    /// open rebuilds and finds them.
    #[test]
    fn rewritten_blocks_drop_the_saved_index() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("rewrite", true);
        {
            let db = open(&dir, true);
            for number in 1..=8 {
                commit(&db, [number], false);
            }
        }
        assert_eq!(load(&dir.join(FILE)).unwrap().unwrap().1 .0, 8);
        {
            let db = open(&dir, false);
            // Block 5 of another chain, as after a head-only rewind to 4,
            // followed by >= MERGE_AT more commits: the dropped file must stay
            // absent until the next open rebuilds cleanly.
            rewrite(&db, 5).unwrap();
            assert!(!dir.join(FILE).exists());
            for number in 6..=10 {
                commit(&db, [number], false);
            }
            db.block_index.as_ref().unwrap().wait_saved();
            assert!(!dir.join(FILE).exists());
            assert_eq!(
                db.read_block_info(hash(5, true)).unwrap(),
                Some(info(5, true))
            );
        }
        let db = open(&dir, false);
        assert!(dir.join(FILE).exists());
        assert_eq!(
            db.read_block_info(hash(5, true)).unwrap(),
            Some(info(5, true))
        );
        assert_reads(&db, (1..=10).filter(|&n| n != 5));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The head committed again unchanged, as the state tree does on its
    /// first commit after an open, keeps the saved index; another block at
    /// the head's number drops it.
    #[test]
    fn recommitted_head_keeps_the_saved_index() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("recommit", true);
        {
            let db = open(&dir, true);
            for number in 1..=8 {
                commit(&db, [number], false);
            }
        }
        let file = dir.join(FILE);
        assert_eq!(load(&file).unwrap().unwrap().1 .0, 8);
        {
            let db = open(&dir, false);
            commit(&db, [8, 9], false);
            assert!(file.exists());
            assert_reads(&db, 1..=9);
        }
        {
            // Loaded from the file, with block 9 from CF 3.
            let db = open(&dir, false);
            assert!(file.exists());
            assert_reads(&db, 1..=9);
            rewrite(&db, 8).unwrap();
            assert!(!file.exists());
        }
        let db = open(&dir, false);
        assert_eq!(
            db.read_block_info(hash(8, true)).unwrap(),
            Some(info(8, true))
        );
        assert_reads(&db, (1..=9).filter(|&n| n != 8));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Commit block `number` of another chain, as after a head-only rewind
    /// below it.
    fn rewrite(db: &Arc<DataBaseRef>, number: u64) -> Result<(), Error> {
        let mut batch = db.prepare_write_batch().unwrap();
        let info = info(number, true);
        db.write_block_hash(&mut batch, number, info.header.hash)
            .unwrap();
        db.write_latest_block_hash(&mut batch, info.header.hash)
            .unwrap();
        db.write_block_info(&mut batch, info).unwrap();
        db.commit(batch)
    }

    /// A file that fails to go keeps the rewrite pending: the next commit
    /// below it drops the file again.
    #[test]
    fn failed_drop_is_retried() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("retry", true);
        let db = open(&dir, true);
        for number in 1..=8 {
            commit(&db, [number], false);
        }
        db.block_index.as_ref().unwrap().wait_saved();
        let file = dir.join(FILE);
        let saved = std::fs::read(&file).unwrap();
        // A directory in its place fails the removal.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert!(rewrite(&db, 5).is_err());
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, saved).unwrap();
        rewrite(&db, 5).unwrap();
        assert!(!file.exists());
        drop(db);
        let db = open(&dir, false);
        assert_eq!(
            db.read_block_info(hash(5, true)).unwrap(),
            Some(info(5, true))
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A move that failed leaves a file that the archive, back on CF 2, does
    /// not keep up to date; the next move rebuilds the index instead.
    #[test]
    fn move_rebuilds_the_index() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("remove", true);
        {
            let db = open(&dir, false);
            commit(&db, 1..=10, false);
            let cf = db.db.cf_handle("2").unwrap();
            db.db.delete_cf(cf, hash(4, false)).unwrap();
        }
        std::env::set_var("ARCHIVE_BLOCK_INDEX", "1");
        let opened = DataBaseRef::open_inner(&dir, 64, false, false, false, false);
        std::env::remove_var("ARCHIVE_BLOCK_INDEX");
        assert!(opened.is_err());
        assert!(dir.join(FILE).exists());
        {
            let db = open(&dir, false);
            assert!(db.block_index.is_none());
            rewrite(&db, 5).unwrap();
            commit(&db, [4], false);
        }
        let db = open(&dir, true);
        assert_eq!(
            db.read_block_info(hash(5, true)).unwrap(),
            Some(info(5, true))
        );
        assert_reads(&db, (1..=10).filter(|&n| n != 5));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent readers never miss a block while background merges rewrite
    /// `LEAFAGE_BLOCK_INDEX` and swap to a fresh `Mmap`; a transient save
    /// failure preserves every block in `recent` until saving succeeds again.
    #[test]
    fn concurrent_reads_across_mmap_merges_and_save_failure_recovery() {
        let dir = temp_dir("concurrent-mmap", false);
        let file = dir.join(FILE);
        let initial: Vec<(H256, u32)> = (1..=20).map(|n| (hash(n, false), n as u32)).collect();
        let index = Arc::new(BlockIndex::new(Shards::empty(4), None, Some(file.clone())));
        index.note(&initial).unwrap();
        index.merge_sync(true);
        assert!(index.state.shards.load().is_mapped());
        assert_eq!(index.len(), 20);

        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for t in 0..4u64 {
                let idx = &index;
                let stop = &stop;
                s.spawn(move || {
                    let mut iter = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let n = 1 + (iter + t * 7) % 20;
                        assert_eq!(idx.candidates(&hash(n, false)), vec![n]);
                        iter += 1;
                    }
                });
            }
            for n in 21..=80u64 {
                index.note(&[(hash(n, false), n as u32)]).unwrap();
                index.committed();
                assert_eq!(index.candidates(&hash(n, false)), vec![n]);
            }
            index.wait_saved();
            stop.store(true, Ordering::Relaxed);
        });

        assert!(index.state.shards.load().is_mapped());
        assert_eq!(index.len(), 80);
        for n in 1..=80u64 {
            assert_eq!(index.candidates(&hash(n, false)), vec![n]);
        }

        // Simulate a failed background save by blocking `.tmp` creation with a
        // directory; all noted blocks must remain queryable and recover cleanly
        // once `.tmp` is unblocked.
        let tmp = file.with_extension("tmp");
        std::fs::create_dir(&tmp).unwrap();
        for n in 81..=84u64 {
            index.note(&[(hash(n, false), n as u32)]).unwrap();
            index.committed();
        }
        index.wait_saved();
        for n in 1..=84u64 {
            assert_eq!(index.candidates(&hash(n, false)), vec![n]);
        }
        assert_eq!(
            *index.state.last.lock().unwrap(),
            Some((80, hash(80, false)))
        );

        std::fs::remove_dir(&tmp).unwrap();
        for n in 85..=88u64 {
            index.note(&[(hash(n, false), n as u32)]).unwrap();
            index.committed();
        }
        index.wait_saved();
        assert_eq!(
            *index.state.last.lock().unwrap(),
            Some((88, hash(88, false)))
        );
        assert_eq!(load(&file).unwrap().unwrap().1, (88, hash(88, false)));
        for n in 1..=88u64 {
            assert_eq!(index.candidates(&hash(n, false)), vec![n]);
        }

        drop(index);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_database_builds_empty_index_then_maps_after_merge() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("empty-init", true);
        let db = open(&dir, true);
        let index = db.block_index.as_ref().unwrap();
        assert!(!dir.join(FILE).exists());
        assert_eq!(index.len(), 0);
        assert_eq!(db.read_block_info(hash(1, false)).unwrap(), None);

        for n in 1..=5 {
            commit(&db, [n], false);
        }
        index.wait_saved();
        assert!(dir.join(FILE).exists());
        assert!(index.state.shards.load().is_mapped());
        assert_reads(&db, 1..=5);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v4_block_index_mmap_across_flushes_restarts_and_rewinds() {
        let _g = super::super::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = temp_dir("v4-mmap", false);
        udt::init_archive_schema(&dir, udt::ArchiveSchema::V4).unwrap();
        {
            let db = open(&dir, false);
            for n in 1..=18 {
                commit(&db, [n], false);
            }
            db.flush().unwrap();
            assert_reads(&db, 1..=18);
        }
        assert!(dir.join(FILE).exists());

        // Reopen loads via mmap + catches up tail blocks (17, 18) from blocks.pfx.
        {
            let db = open(&dir, false);
            let index = db.block_index.as_ref().unwrap();
            assert!(index.state.shards.load().is_mapped());
            assert_reads(&db, 1..=18);
        }

        // Deleting `LEAFAGE_BLOCK_INDEX` forces a rebuild from `v4/blocks.pfx`
        // that writes and immediately mmaps the rebuilt file.
        std::fs::remove_file(dir.join(FILE)).unwrap();
        {
            let db = open(&dir, false);
            let index = db.block_index.as_ref().unwrap();
            assert!(dir.join(FILE).exists());
            assert!(index.state.shards.load().is_mapped());
            assert_reads(&db, 1..=18);
        }
        {
            let maint = DataBaseRef::open_for_rewind(&dir, 64).unwrap();
            maint.rewind_to(&info(10, false), true).unwrap();
        }

        // Reopen after v4 rewind detects stale `LEAFAGE_BLOCK_INDEX` (`last = 18`
        // > rewound head `10`), rebuilds + mmaps up to 10, and accepts a fork.
        let db = open(&dir, false);
        assert!(db
            .block_index
            .as_ref()
            .unwrap()
            .state
            .shards
            .load()
            .is_mapped());
        assert_reads(&db, 1..=10);
        assert_eq!(db.read_block_info(hash(11, false)).unwrap(), None);
        rewrite(&db, 11).unwrap();
        assert_eq!(
            db.read_block_info(hash(11, true)).unwrap(),
            Some(info(11, true))
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_headers_and_shard_bounds_are_rejected() {
        let dir = temp_dir("malformed", false);
        let file = dir.join(FILE);
        let blocks: Vec<(H256, u32)> = (1..=12).map(|n| (hash(n, false), n as u32)).collect();
        index_of(1, &blocks).save_to(&file).unwrap();
        let valid = std::fs::read(&file).unwrap();

        let resign = |mut raw: Vec<u8>| -> Vec<u8> {
            let end = raw.len() - CRC_BYTES;
            let mut h = crc32fast::Hasher::new();
            h.update(&raw[..end]);
            let crc = h.finalize();
            raw[end..].copy_from_slice(&crc.to_le_bytes());
            raw
        };

        // Too short (< 68 bytes).
        std::fs::write(&file, [0u8; 32]).unwrap();
        assert!(load(&file).is_err());

        // Bad magic.
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        std::fs::write(&file, resign(bad_magic)).unwrap();
        assert!(load(&file)
            .err()
            .unwrap()
            .to_string()
            .contains("not an archive block index"));

        // Bucket bits > 24.
        let mut bad_k = valid.clone();
        bad_k[8..12].copy_from_slice(&25u32.to_le_bytes());
        std::fs::write(&file, resign(bad_k)).unwrap();
        assert!(load(&file)
            .err()
            .unwrap()
            .to_string()
            .contains("bad bucket bits"));

        // `last` > u32::MAX.
        let mut bad_last = valid.clone();
        bad_last[24..32].copy_from_slice(&(u64::from(u32::MAX) + 1).to_le_bytes());
        std::fs::write(&file, resign(bad_last)).unwrap();
        assert!(load(&file)
            .err()
            .unwrap()
            .to_string()
            .contains("bad last block"));

        // Non-zero initial bucket offset in shard 0 (with recalculated CRC).
        let mut bad_off0 = valid;
        bad_off0[HEADER_BYTES..HEADER_BYTES + 4].copy_from_slice(&1u32.to_le_bytes());
        std::fs::write(&file, resign(bad_off0)).unwrap();
        assert!(load(&file).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partitioned_rebuild_matches_in_memory_rebuild_byte_for_byte() {
        struct MockBlockHashes {
            blocks: std::collections::BTreeMap<u64, H256>,
        }

        impl BlockHashes for MockBlockHashes {
            fn last(&self) -> Result<Option<(u64, H256)>, Error> {
                Ok(self.blocks.iter().next_back().map(|(&n, &h)| (n, h)))
            }

            fn hash(&self, number: u64) -> Result<Option<H256>, Error> {
                Ok(self.blocks.get(&number).copied())
            }

            fn scan(
                &self,
                from: u64,
                to: u64,
                f: &mut dyn FnMut(u64, H256) -> Result<(), Error>,
            ) -> Result<(), Error> {
                for (&number, &h) in self.blocks.range(from..to) {
                    f(number, h)?;
                }
                Ok(())
            }
        }

        let mut blocks_map = std::collections::BTreeMap::new();
        // Spread blocks across shards 0x00..=0xfe (leaving shard 0xff empty),
        // with sparse gaps.
        for n in 1..=3_600u64 {
            if n % 7 == 0 || (1_000..1_200).contains(&n) {
                continue;
            }
            let mut h = hash(n, false);
            h.0[0] = (n % 255) as u8;
            blocks_map.insert(n, h);
        }
        // Concentrate >2x SPILL_FLUSH_ENTRIES in shard 0x42 to exercise mid-scan
        // flushes across multiple scan threads.
        for n in 4_000..6_600u64 {
            let mut h = hash(n, false);
            h.0[0] = 0x42;
            blocks_map.insert(n, h);
        }
        // Deliberate duplicate 8-byte hash prefixes on distinct block numbers.
        let dup_base = blocks_map[&41];
        for (idx, n) in [7_001u64, 7_002, 7_050].into_iter().enumerate() {
            let mut h = dup_base;
            h.0[31] = (idx as u8).wrapping_add(1);
            blocks_map.insert(n, h);
        }
        let fixture = MockBlockHashes { blocks: blocks_map };

        let dir_mem = temp_dir("part-mem", false);
        let dir_part = temp_dir("part-spill", false);

        let mem_index = BlockIndex::rebuild(&fixture, &dir_mem).unwrap();

        let (last_num, last_hash) = fixture.last().unwrap().unwrap();
        let blocks = last_num + 1;
        let k = bucket_bits(blocks);
        let (last_h, last_u32) = entry(&last_hash, last_num).unwrap();
        let part_path = dir_part.join(FILE);
        // Use a 64-entry flush threshold so shard 0x42 (2,600 entries across 8 scan
        // threads) triggers dozens of mid-scan chunk flushes concurrently.
        let part_index = BlockIndex::build_inner_partitioned_with_flush(
            &fixture,
            &part_path,
            blocks,
            k,
            (last_u32, last_h),
            64,
        )
        .unwrap();

        // Output files must be byte-for-byte identical.
        let mem_bytes = std::fs::read(dir_mem.join(FILE)).unwrap();
        let part_bytes = std::fs::read(&part_path).unwrap();
        assert_eq!(mem_bytes, part_bytes);

        // No temporary spill or sink files may remain on disk.
        for entry in std::fs::read_dir(&dir_part).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".runs.tmp.") && !name.ends_with(".tmp"),
                "unexpected leftover temp file: {name}"
            );
        }

        assert!(part_index.state.shards.load().is_mapped());
        assert_eq!(part_index.len(), mem_index.len());
        assert_eq!(part_index.len(), fixture.blocks.len());

        // Every block lookup must match between both indices.
        for (&n, &h) in &fixture.blocks {
            assert_eq!(
                part_index.candidates(&h),
                mem_index.candidates(&h),
                "candidates mismatch for block {n}"
            );
            assert!(part_index.contains(&h, n), "missing block {n}");
        }
        // Empty shard and missing hash lookups match too.
        assert!(part_index.candidates(&H256::repeat_byte(0xff)).is_empty());
        assert_eq!(
            part_index.candidates(&H256::repeat_byte(0x42)),
            mem_index.candidates(&H256::repeat_byte(0x42))
        );
        // Duplicate prefix lookup returns all colliding block numbers.
        let dup_cands = part_index.candidates(&dup_base);
        for n in [41u64, 7_001, 7_002, 7_050] {
            assert!(dup_cands.contains(&n), "missing duplicate-prefix block {n}");
        }

        // Saved file also round-trips cleanly via `load`.
        let (loaded_shards, loaded_last) = load(&part_path).unwrap().unwrap();
        assert_eq!(loaded_last, (last_u32, last_h));
        assert_eq!(loaded_shards.blocks, fixture.blocks.len());

        drop(loaded_shards);
        drop(part_index);
        drop(mem_index);
        let _ = std::fs::remove_dir_all(&dir_mem);
        let _ = std::fs::remove_dir_all(&dir_part);
    }

    #[test]
    fn partitioned_rebuild_rejects_spill_faults_and_cleans_temp_files() {
        struct FaultyBlockHashes {
            dir: PathBuf,
            mode: u8,
        }

        impl FaultyBlockHashes {
            fn find_runs_tmp(&self) -> PathBuf {
                std::fs::read_dir(&self.dir)
                    .unwrap()
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .find(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.contains(".runs.tmp."))
                    })
                    .expect("active runs.tmp spill file")
            }
        }

        impl BlockHashes for FaultyBlockHashes {
            fn last(&self) -> Result<Option<(u64, H256)>, Error> {
                Ok(Some((4_000_000, hash(4_000_000, false))))
            }

            fn hash(&self, n: u64) -> Result<Option<H256>, Error> {
                Ok(Some(hash(n, false)))
            }

            fn scan(
                &self,
                from: u64,
                to: u64,
                f: &mut dyn FnMut(u64, H256) -> Result<(), Error>,
            ) -> Result<(), Error> {
                if from == 0 {
                    for n in 0..3_100u64 {
                        let mut h = hash(n, false);
                        h.0[0] = 0x11;
                        f(n, h)?;
                    }
                    let spill = self.find_runs_tmp();
                    match self.mode {
                        1 => {
                            // Corrupt one byte inside an already-flushed chunk.
                            let file = OpenOptions::new().read(true).write(true).open(&spill)?;
                            let mut byte = [0u8; 1];
                            read_exact_at(&file, &mut byte, 12)?;
                            byte[0] ^= 0xff;
                            write_all_at(&file, &byte, 12)?;
                        }
                        2 => {
                            return Err(Error::UnSupported("simulated scanner failure".into()));
                        }
                        3 => {
                            // Truncate the spill file mid-scan so flushed chunks hit EOF/zero hole.
                            OpenOptions::new().write(true).open(&spill)?.set_len(0)?;
                        }
                        _ => unreachable!(),
                    }
                }
                if from <= 4_000_000 && to > 4_000_000 {
                    f(4_000_000, hash(4_000_000, false))?;
                }
                Ok(())
            }
        }

        for mode in [1u8, 2, 3] {
            let dir = temp_dir(&format!("part-fault-{mode}"), false);
            let db = FaultyBlockHashes {
                dir: dir.clone(),
                mode,
            };
            let res = BlockIndex::rebuild(&db, &dir);
            assert!(res.is_err(), "mode {mode} unexpectedly succeeded");
            assert!(!dir.join(FILE).exists(), "mode {mode} published final index");
            let remaining: Vec<String> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                remaining.is_empty(),
                "mode {mode} leaked temporary files: {remaining:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Pre-existing stale `LEAFAGE_BLOCK_INDEX.runs.tmp.<pid>.<next_seq>` left by a
        // SIGKILL/OOMKilled container with PID 1 must neither block `rebuild`/`open`
        // nor remain orphaned on disk.
        let restart_dir = temp_dir("part-stale-restart", false);
        let forced_seq = SPILL_SEQ.load(Ordering::Relaxed);
        let stale_path =
            restart_dir.join(format!("{FILE}.runs.tmp.{}.{forced_seq}", std::process::id()));
        std::fs::write(&stale_path, b"stale-spill-bytes").unwrap();

        struct SimpleHashes;
        impl BlockHashes for SimpleHashes {
            fn last(&self) -> Result<Option<(u64, H256)>, Error> {
                Ok(Some((2, hash(2, false))))
            }
            fn hash(&self, n: u64) -> Result<Option<H256>, Error> {
                Ok((n <= 2).then(|| hash(n, false)))
            }
            fn scan(
                &self,
                from: u64,
                to: u64,
                f: &mut dyn FnMut(u64, H256) -> Result<(), Error>,
            ) -> Result<(), Error> {
                for n in from..to.min(3) {
                    f(n, hash(n, false))?;
                }
                Ok(())
            }
        }

        let part_path = restart_dir.join(FILE);
        let k = bucket_bits(3);
        let (last_h, last_u32) = entry(&hash(2, false), 2).unwrap();
        // Direct partitioned build skips pre-existing `.0` via `AlreadyExists` retry.
        let idx = BlockIndex::build_inner_partitioned_with_flush(
            &SimpleHashes,
            &part_path,
            3,
            k,
            (last_u32, last_h),
            2,
        )
        .unwrap();
        assert_eq!(idx.len(), 3);
        drop(idx);
        assert!(stale_path.exists());
        // Startup `open` sweeps any leftover `.runs.tmp.*` files in `dir`.
        let reopened = BlockIndex::open(&SimpleHashes, &restart_dir).unwrap();
        assert_eq!(reopened.len(), 3);
        assert!(!stale_path.exists());
        drop(reopened);
        let _ = std::fs::remove_dir_all(&restart_dir);
    }
}
