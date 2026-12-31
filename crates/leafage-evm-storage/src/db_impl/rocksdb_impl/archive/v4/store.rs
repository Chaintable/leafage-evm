//! The layered store of archive schema v4: a memtable and immutable delta
//! segments over immutable base files, with the background work that moves
//! versions down (`docs/ArchiveSchemaV4.md`, "Store").
//!
//! Readers work on a [`View`], an immutable snapshot of the layers swapped
//! atomically; files stay open as long as a view holds them, so removing a
//! merged file never disturbs a reader. Every change of the file set is
//! recorded in `MANIFEST` (written aside, synced, renamed) before the view
//! shows it. Files not in the manifest are leftovers of an interrupted
//! write and are removed at open.

use super::super::udt::hex;
use super::codec::{self, key_len, Look, Next, Val};
use super::corrupt;
use super::file::{
    self, bloom_path, remove_page_file, sync_dir, write_file_synced, Bloom, Cursor, Dict,
    MergeIter, PageFile, PageWriter, Rec, SeqReader,
};
use super::mem::Mem;
use super::side::{
    self, BlockRec, Blocks, BlocksAppend, BlocksMeta, CodeScan, Codes, CodesAppend, CodesMeta,
};
use crate::db_impl::error::Error;
use crate::metrics::ARCHIVE_V4_METRICS as M;
use arc_swap::ArcSwap;
use quick_cache::sync::{Cache as QuickCache, GuardResult};
use quick_cache::Weighter;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

const MANIFEST: &str = "MANIFEST";
const LOCK: &str = "LOCK";
const MANIFEST_MAGIC: &str = "leafage-archive-v4 1";
/// Dictionary id of "no dictionary".
const NO_DICT: u32 = 0;
/// zstd level of delta segments: they are rewritten into the base soon.
const SEGMENT_LEVEL: i32 = 3;

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(default)
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(default)
}

/// Tuning of a [`Store`].
#[derive(Clone, Debug)]
pub(crate) struct Options {
    /// Memory for the page index, the filters and the page cache together.
    pub(crate) budget_bytes: u64,
    /// The memtable becomes a segment at this size...
    pub(crate) flush_bytes: u64,
    /// ...or once it spans this many blocks.
    pub(crate) flush_blocks: u64,
    /// Segments of one level merged into one of the next.
    pub(crate) tiers: usize,
    /// A base file is closed at the first key boundary past this size.
    pub(crate) base_file_bytes: u64,
    /// zstd level of base files.
    pub(crate) base_level: i32,
    /// Device bytes per second segment merges, base rewrites and merges of
    /// the code table may read and write, together; 0: no cap.
    pub(crate) rewrite_bytes_per_sec: f64,
    /// A base rewrite starts when the delta exceeds this share of the base...
    pub(crate) delta_ratio: f64,
    /// ...and this size...
    pub(crate) delta_min_bytes: u64,
    /// ...or when the segment filters take this much memory.
    pub(crate) delta_filter_bytes: u64,
    /// The table from code hash to code is saved in `code.map`, and mapped,
    /// from this many codes on; below, and with 0 always, it is in memory.
    pub(crate) code_map_min_codes: u64,
    /// Memory for decoded chunks of block infos.
    pub(crate) block_cache_bytes: u64,
    /// Maximum memory for the store's cache of decompressed pages within
    /// `budget_bytes`; 0 disables the cap and uses the full residual.
    pub(crate) max_page_cache_bytes: u64,
    /// How often the background looks whether a base rewrite is due.
    pub(crate) rewrite_check: Duration,
    /// Segment merges, base rewrites and merges of the code table wait while
    /// lookups read this many pages a second or more from outside the store's page cache (0: they
    /// never wait), see [`LoadGate`]...
    pub(crate) pause_reads_per_sec: f64,
    /// ...and go on once the lookups have read fewer for this long.
    pub(crate) resume_after: Duration,
    /// The delta at which this node starts a base rewrite is raised by up
    /// to this share, by a hash of the host name: replicas restored from one
    /// snapshot hold the same delta and would otherwise all start together.
    pub(crate) rewrite_jitter: f64,
    /// Nice value of the threads of that work (0: as the process).
    pub(crate) background_nice: i32,
    /// Run flushes, merges and base rewrites on background threads. Without
    /// it a flush runs inside the write that fills the memtable, and the
    /// rest only when called.
    pub(crate) background: bool,
    /// File where the hot `(fid, page_idx)` coordinates of the page cache are
    /// persisted for warm restarts (`None`: disabled, as on bulk load,
    /// maintenance and offline tools).
    pub(crate) page_cache_snapshot_path: Option<PathBuf>,
}

impl Options {
    /// A serving node: `budget_bytes` of memory, tuned by `ARCHIVE_V4_*`.
    pub(crate) fn serving(budget_bytes: u64) -> Self {
        Self {
            budget_bytes,
            flush_bytes: env_u64("ARCHIVE_V4_FLUSH_MB", 512) << 20,
            flush_blocks: env_u64("ARCHIVE_V4_FLUSH_BLOCKS", 4800).max(1),
            tiers: env_u64("ARCHIVE_V4_TIERS", 8).max(2) as usize,
            base_file_bytes: (env_f64("ARCHIVE_V4_BASE_FILE_MB", 2048.0) * (1 << 20) as f64) as u64,
            base_level: env_u64("ARCHIVE_V4_BASE_ZSTD_LEVEL", 3) as i32,
            rewrite_bytes_per_sec: env_f64("ARCHIVE_V4_REWRITE_MBPS", 32.0) * 1e6,
            delta_ratio: env_f64("ARCHIVE_V4_DELTA_PERCENT", 4.0) / 100.0,
            delta_min_bytes: env_u64("ARCHIVE_V4_DELTA_MIN_MB", 4096) << 20,
            delta_filter_bytes: env_u64("ARCHIVE_V4_DELTA_FILTER_MB", 1024) << 20,
            code_map_min_codes: env_u64(side::SAVE_FROM_VAR, 0),
            block_cache_bytes: env_u64("ARCHIVE_V4_BLOCK_CACHE_MB", 64) << 20,
            max_page_cache_bytes: env_u64("ARCHIVE_V4_PAGE_CACHE_MB", 2048) << 20,
            rewrite_check: Duration::from_secs_f64(
                env_f64("ARCHIVE_V4_REWRITE_CHECK_SECS", 30.0).max(0.01),
            ),
            pause_reads_per_sec: env_f64("ARCHIVE_V4_PAUSE_READS", 2000.0),
            resume_after: Duration::from_secs_f64(
                env_f64("ARCHIVE_V4_RESUME_SECS", 300.0).max(0.0),
            ),
            rewrite_jitter: env_f64("ARCHIVE_V4_REWRITE_JITTER_PERCENT", 25.0).max(0.0) / 100.0,
            background_nice: env_u64("ARCHIVE_V4_BACKGROUND_NICE", 19).min(19) as i32,
            background: true,
            page_cache_snapshot_path: None,
        }
    }

    /// Bulk load: nobody reads, so the base is rewritten unthrottled and
    /// only when the delta has grown to half of it.
    pub(crate) fn bulk_load(budget_bytes: u64) -> Self {
        Self {
            rewrite_bytes_per_sec: 0.0,
            delta_ratio: 0.5,
            delta_filter_bytes: u64::MAX,
            max_page_cache_bytes: 0,
            pause_reads_per_sec: 0.0,
            rewrite_jitter: 0.0,
            page_cache_snapshot_path: None,
            ..Self::serving(budget_bytes)
        }
    }

    /// Offline tools: no background work.
    pub(crate) fn maintenance(budget_bytes: u64) -> Self {
        Self {
            rewrite_bytes_per_sec: 0.0,
            max_page_cache_bytes: 0,
            pause_reads_per_sec: 0.0,
            rewrite_jitter: 0.0,
            background: false,
            page_cache_snapshot_path: None,
            ..Self::serving(budget_bytes)
        }
    }
}

fn kind_tag(kind: usize) -> char {
    if kind == 1 {
        's'
    } else {
        'a'
    }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// A base file: every version of its keys up to `hi`.
struct BaseFile {
    file: Arc<PageFile>,
    /// File name without extension, relative to the store directory.
    name: String,
    hi: u64,
    records: u64,
    /// First key of the file, zero-padded. A base file covers the keys from
    /// this one up to the next file's.
    first_key: [u8; 64],
}

/// A delta segment: every version of the blocks `lo..=hi`.
struct Seg {
    file: Arc<PageFile>,
    name: String,
    lo: u64,
    hi: u64,
    level: u32,
    records: u64,
    distinct: u64,
    bloom: Bloom,
}

/// An immutable snapshot of the store's layers.
#[derive(Clone)]
struct View {
    active: Arc<Mem>,
    /// The memtable being written to a segment.
    frozen: Option<Arc<Mem>>,
    /// Per kind (0 accounts, 1 storage), oldest first.
    segs: [Vec<Arc<Seg>>; 2],
    /// Per kind, in key order.
    base: [Vec<Arc<BaseFile>>; 2],
    /// The valid part of the block and code files.
    blocks: BlocksMeta,
    codes: CodesMeta,
}

impl View {
    fn base_index(&self, kind: usize, key: &[u8]) -> Option<usize> {
        let k = key.len();
        self.base[kind]
            .partition_point(|b| b.first_key[..k] <= *key)
            .checked_sub(1)
    }

    /// The last block held by the files, if they hold any.
    fn durable(&self) -> Option<u64> {
        self.segs
            .iter()
            .flatten()
            .map(|s| s.hi)
            .chain(self.base.iter().flatten().map(|b| b.hi))
            .chain(self.blocks.last())
            .max()
    }

    /// Segments of `kind` not yet in every base file: the delta.
    fn delta(&self, kind: usize) -> impl Iterator<Item = &Arc<Seg>> {
        let min_hi = self.base[kind].iter().map(|b| b.hi).min();
        self.segs[kind]
            .iter()
            .filter(move |s| min_hi.is_none_or(|m| s.hi > m))
    }
}

#[derive(Clone, Copy)]
struct PageWeighter;

impl Weighter<u64, Arc<[u8]>> for PageWeighter {
    /// What the page takes in memory: the allocator rounds a size up to
    /// one of four classes per power of two (jemalloc), and the cache and
    /// the `Arc` add their own.
    fn weight(&self, _: &u64, v: &Arc<[u8]>) -> u64 {
        let len = (v.len() as u64 + 16).max(64);
        let step = (len - 1).next_power_of_two() / 8;
        len.next_multiple_of(step) + 96
    }
}

type PageCache = QuickCache<u64, Arc<[u8]>, PageWeighter>;

struct UncachedPageReq {
    file: Arc<PageFile>,
    page_idx: usize,
}

type PageFetchResult = (Result<Arc<[u8]>, Error>, u64);

struct PageBatchJob {
    inner: Arc<Inner>,
    reqs: Vec<UncachedPageReq>,
    next_idx: AtomicUsize,
    results: Vec<Mutex<Option<PageFetchResult>>>,
    remaining: AtomicUsize,
    done_lock: Mutex<bool>,
    done_cv: Condvar,
}

impl PageBatchJob {
    #[inline]
    fn is_exhausted(&self) -> bool {
        self.next_idx.load(Ordering::Relaxed) >= self.reqs.len()
    }

    fn work_one(&self) -> bool {
        let idx = self.next_idx.fetch_add(1, Ordering::Relaxed);
        if idx >= self.reqs.len() {
            return false;
        }
        let req = &self.reqs[idx];
        let mut reads = 0u64;
        let res = self.inner.page(&req.file, req.page_idx, &mut reads);
        *self.results[idx].lock().unwrap() = Some((res, reads));
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut done = self.done_lock.lock().unwrap();
            *done = true;
            self.done_cv.notify_all();
        }
        idx + 1 < self.reqs.len()
    }
}

/// Global physical page-read concurrency gate (`(cores * 4).clamp(16, 32)`).
///
/// Bounds concurrent device `pread` + zstd page decompressions across all RPC
/// and `PageReadPool` threads. Page-cache hits return before touching this
/// gate; during cold-cache traffic bursts (e.g. hundreds of `spawn_blocking`
/// workers), capping in-flight reads prevents block-queue flooding and
/// speculative `POSIX_FADV_WILLNEED` storms from inflating single-page latency.
struct IoReadGate {
    limit: usize,
    in_flight: AtomicUsize,
    active: Mutex<usize>,
    cv: Condvar,
}

struct IoReadPermit(&'static IoReadGate);

impl Drop for IoReadPermit {
    #[inline]
    fn drop(&mut self) {
        let gate = self.0;
        let mut cur = gate.active.lock().unwrap();
        *cur -= 1;
        gate.in_flight.store(*cur, Ordering::Relaxed);
        let wake = *cur < gate.limit;
        drop(cur);
        if wake {
            gate.cv.notify_one();
        }
    }
}

impl IoReadGate {
    fn global() -> &'static Self {
        static GATE: std::sync::LazyLock<IoReadGate> = std::sync::LazyLock::new(|| {
            let limit = std::thread::available_parallelism()
                .map_or(16, |n| n.get().saturating_mul(4))
                .clamp(16, 32);
            IoReadGate {
                limit,
                in_flight: AtomicUsize::new(0),
                active: Mutex::new(0),
                cv: Condvar::new(),
            }
        });
        &GATE
    }

    #[inline]
    fn acquire(&'static self) -> IoReadPermit {
        let mut cur = self.active.lock().unwrap();
        while *cur >= self.limit {
            cur = self.cv.wait(cur).unwrap();
        }
        *cur += 1;
        self.in_flight.store(*cur, Ordering::Relaxed);
        drop(cur);
        IoReadPermit(self)
    }

    #[inline]
    fn is_congested(&self) -> bool {
        self.in_flight.load(Ordering::Relaxed) >= self.limit / 2
    }

    #[inline]
    fn is_saturated(&self) -> bool {
        self.in_flight.load(Ordering::Relaxed) >= self.limit
    }
}

/// Shared bounded worker pool for parallel page reads and zstd dictionary
/// decompression on multi-page cache misses. Persistent threads keep their
/// pooled `ReadCtx` (`AlignedBuf` + `zstd::DCtx` + scratch buffer) warm
/// across batches without per-request thread spawn or buffer allocation churn.
struct PageReadPool {
    workers: usize,
    queue: Mutex<std::collections::VecDeque<Arc<PageBatchJob>>>,
    cv: Condvar,
}

impl PageReadPool {
    fn global() -> &'static Arc<Self> {
        static POOL: std::sync::LazyLock<Arc<PageReadPool>> = std::sync::LazyLock::new(|| {
            let par = std::thread::available_parallelism()
                .map_or(4, |n| n.get())
                .clamp(2, 8);
            let workers = par - 1;
            let pool = Arc::new(PageReadPool {
                workers,
                queue: Mutex::new(std::collections::VecDeque::new()),
                cv: Condvar::new(),
            });
            for id in 0..workers {
                let pool = pool.clone();
                let _ = std::thread::Builder::new()
                    .name(format!("v4-read-{id}"))
                    .spawn(move || pool.worker_loop());
            }
            pool
        });
        &POOL
    }

    fn worker_loop(&self) {
        loop {
            let job = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    while let Some(front) = q.front() {
                        if !front.is_exhausted() {
                            break;
                        }
                        q.pop_front();
                    }
                    if let Some(front) = q.front() {
                        break front.clone();
                    }
                    q = self.cv.wait(q).unwrap();
                }
            };
            while job.work_one() {}
        }
    }

    fn fetch_all(&self, inner: &Arc<Inner>, reqs: Vec<UncachedPageReq>) -> Vec<PageFetchResult> {
        let n = reqs.len();
        let gate = IoReadGate::global();
        if n >= 2 && !gate.is_congested() {
            for req in reqs.iter().take(8) {
                req.file.advise_willneed(req.page_idx);
            }
        }
        if n < 4 || self.workers == 0 || gate.is_saturated() {
            return reqs
                .into_iter()
                .map(|req| {
                    let mut reads = 0u64;
                    let res = inner.page(&req.file, req.page_idx, &mut reads);
                    (res, reads)
                })
                .collect();
        }
        let job = Arc::new(PageBatchJob {
            inner: inner.clone(),
            results: (0..n).map(|_| Mutex::new(None)).collect(),
            next_idx: AtomicUsize::new(0),
            remaining: AtomicUsize::new(n),
            done_lock: Mutex::new(false),
            done_cv: Condvar::new(),
            reqs,
        });
        {
            let mut q = self.queue.lock().unwrap();
            q.push_back(job.clone());
        }
        let helper_target = (n / 2).min(self.workers);
        if helper_target >= self.workers {
            self.cv.notify_all();
        } else {
            for _ in 0..helper_target {
                self.cv.notify_one();
            }
        }
        while job.work_one() {}
        if job.remaining.load(Ordering::Acquire) > 0 {
            let mut done = job.done_lock.lock().unwrap();
            while !*done {
                done = job.done_cv.wait(done).unwrap();
            }
        }
        {
            let mut q = self.queue.lock().unwrap();
            while q.front().is_some_and(|f| f.is_exhausted()) {
                q.pop_front();
            }
        }
        job.results
            .iter()
            .map(|slot| slot.lock().unwrap().take().expect("all pages fetched"))
            .collect()
    }
}

/// State behind the publication lock.
struct State {
    next_fid: u32,
    next_dict: u32,
    dicts: HashMap<u32, Arc<Dict>>,
    /// Dictionary of new segments, per kind.
    segdict: [u32; 2],
    /// Per kind, the block a base rewrite pass under way folds the delta
    /// up to (0: no pass). It is in the manifest, so that a pass cut short
    /// goes on with the files it had not reached.
    pass: [u64; 2],
    /// The block a rewind under way goes back to. It is in the manifest
    /// while files are trimmed one by one: between two of them the store
    /// holds some keys up to that block and others beyond it.
    rewinding: Option<u64>,
}

/// A result of [`Store::get`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Read {
    /// The greatest version at or below the read height: block and value.
    pub(crate) found: Option<(u64, Val)>,
    /// The answer holds for every height below this block: the key has no
    /// version in between. `u64::MAX`: none up to the store's head. It may
    /// be lower than the key's real next version, never higher.
    pub(crate) next: u64,
}

struct Inner {
    dir: PathBuf,
    opts: Options,
    cache: PageCache,
    cache_capacity_bytes: u64,
    view: ArcSwap<View>,
    /// One writer at a time.
    write: Mutex<()>,
    /// Publication of views and the manifest.
    state: Mutex<State>,
    /// Next block expected by `apply`: one above the last applied.
    next_block: AtomicU64,
    /// Wakes the flusher (a memtable was frozen) and writers waiting on it.
    flush_lock: Mutex<()>,
    flush_cv: Condvar,
    /// One base rewrite pass, and one segment merge, at a time.
    rewriting: Mutex<()>,
    merging: Mutex<()>,
    /// Wakes the rewriter early.
    rewrite_lock: Mutex<bool>,
    rewrite_cv: Condvar,
    /// The merger sleeps here until a flush adds a segment.
    merge_lock: Mutex<bool>,
    merge_cv: Condvar,
    /// Wakes the thread that saves the code table after a flush.
    code_lock: Mutex<bool>,
    code_cv: Condvar,
    /// Serializes startup warmup, periodic saves and shutdown page-cache
    /// snapshot writes within this store instance.
    snapshot_io_lock: Mutex<()>,
    /// Wakes the periodic page-cache snapshotter on shutdown.
    snapshot_wake_lock: Mutex<bool>,
    snapshot_wake_cv: Condvar,
    /// When the background IO accounted so far is paid for: see
    /// [`Throttle`].
    paced: Mutex<Instant>,
    /// Pages lookups read from outside the page cache, and whether that
    /// keeps background IO waiting: see [`LoadGate`].
    lookup_reads: AtomicU64,
    gate: Mutex<LoadGate>,
    /// Background threads waiting at the gate now.
    gate_waiters: AtomicUsize,
    /// See [`Options::rewrite_jitter`].
    rewrite_factor: f64,
    stop: AtomicBool,
    /// A background flush or merge failed; writes report it.
    failed: Mutex<Option<String>>,
    /// Block infos and code: see [`side`].
    blocks: Blocks,
    codes: Codes,
    /// Held while the store is open: one process at a time.
    _lock: std::fs::File,
}

/// The versions of one block: its number, accounts and slots.
pub(crate) type BlockVersions<'a> = (u64, &'a [([u8; 32], Val)], &'a [([u8; 64], [u8; 32])]);

/// Outcome of startup `LEAFAGE_V4_HOT_PAGES` restoration for a schema v4 archive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageCacheRestoreReport {
    pub snapshot_present: bool,
    pub declared_pages: usize,
    pub valid_pages: usize,
    pub stale_pages: usize,
    pub downsampled_pages: usize,
    pub warmed_pages: u64,
    pub failed_spans: usize,
    pub stored_bytes: u64,
    pub cache_weight_bytes: u64,
    pub elapsed_ms: u64,
}

/// Ranked hashed contract account keys and `(addr_key, slot_key)` pairs
/// discovered from recent Archive Schema v4 delta segments on local disk.
#[derive(Clone, Debug, Default)]
pub struct RecentHotKeys {
    /// `(addr_key, distinct_block_touches)` sorted by descending touches.
    pub accounts: Vec<(leafage_evm_types::H256, u32)>,
    /// `((addr_key, slot_key), distinct_block_touches)` sorted by descending touches.
    pub slots: Vec<((leafage_evm_types::H256, leafage_evm_types::H256), u32)>,
    pub scanned_segments: usize,
    pub scanned_pages: usize,
    pub scanned_records: usize,
    pub io_bytes: u64,
    pub had_error: bool,
}

/// See the module documentation.
pub(crate) struct Store {
    inner: Arc<Inner>,
    threads: Mutex<Vec<std::thread::JoinHandle<()>>>,
    restore_report: PageCacheRestoreReport,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("v4::Store")
            .field("dir", &self.inner.dir)
            .field("head", &self.head())
            .finish()
    }
}

/// A base file listed for a new store by [`Store::create_with_base`].
pub(crate) struct NewBase {
    /// File id, unique among the files listed.
    pub(crate) fid: u32,
    pub(crate) storage: bool,
    /// File name without extension, in the store directory.
    pub(crate) name: String,
    /// Dictionary file name in the store directory; `None`: no dictionary.
    pub(crate) dict: Option<String>,
    pub(crate) hi: u64,
    pub(crate) records: u64,
    pub(crate) first_key: [u8; 64],
}

struct ManifestData {
    next_fid: u32,
    next_dict: u32,
    /// id -> file name.
    dicts: Vec<(u32, String)>,
    segdict: [u32; 2],
    /// The target of a base rewrite pass under way, per kind (0: none).
    pass: [u64; 2],
    /// The block a rewind under way goes back to.
    rewinding: Option<u64>,
    /// kind, fid, dict, hi, records, name, first key.
    base: Vec<(usize, u32, u32, u64, u64, String, [u8; 64])>,
    /// kind, fid, dict, lo, hi, level, records, distinct, name.
    segs: Vec<(usize, u32, u32, u64, u64, u32, u64, u64, String)>,
    blocks: BlocksMeta,
    codes: CodesMeta,
}

impl ManifestData {
    fn empty() -> Self {
        Self {
            next_fid: 1,
            next_dict: 1,
            dicts: Vec::new(),
            segdict: [NO_DICT; 2],
            pass: [0; 2],
            rewinding: None,
            base: Vec::new(),
            segs: Vec::new(),
            blocks: BlocksMeta::default(),
            codes: CodesMeta::default(),
        }
    }

    fn parse(text: &str) -> Result<Self, Error> {
        let mut lines = text.lines();
        if lines.next() != Some(MANIFEST_MAGIC) {
            return Err(corrupt("unknown manifest version"));
        }
        let mut m = Self::empty();
        for line in lines {
            let bad = || corrupt(format!("manifest line {line:?}"));
            let f: Vec<&str> = line.split_whitespace().collect();
            let num = |i: usize| -> Result<u64, Error> {
                f.get(i).and_then(|s| s.parse().ok()).ok_or_else(bad)
            };
            let text = |i: usize| -> Result<String, Error> {
                f.get(i).map(|s| s.to_string()).ok_or_else(bad)
            };
            match f.first().copied() {
                None => {}
                Some("next_fid") => m.next_fid = num(1)? as u32,
                Some("next_dict") => m.next_dict = num(1)? as u32,
                Some("dict") => m.dicts.push((num(1)? as u32, text(2)?)),
                Some("segdict") => {
                    let kind = num(1)? as usize;
                    *m.segdict.get_mut(kind).ok_or_else(bad)? = num(2)? as u32;
                }
                Some("pass") => {
                    let kind = num(1)? as usize;
                    *m.pass.get_mut(kind).ok_or_else(bad)? = num(2)?;
                }
                Some("rewinding") => m.rewinding = Some(num(1)?),
                Some("base") => {
                    let key = f.get(7).and_then(|s| unhex(s)).ok_or_else(bad)?;
                    let kind = num(1)? as usize;
                    if kind > 1 || key.len() != key_len(kind == 1) {
                        return Err(bad());
                    }
                    let mut first_key = [0u8; 64];
                    first_key[..key.len()].copy_from_slice(&key);
                    m.base.push((
                        kind,
                        num(2)? as u32,
                        num(3)? as u32,
                        num(4)?,
                        num(5)?,
                        text(6)?,
                        first_key,
                    ));
                }
                Some("seg") => {
                    let kind = num(1)? as usize;
                    if kind > 1 {
                        return Err(bad());
                    }
                    m.segs.push((
                        kind,
                        num(2)? as u32,
                        num(3)? as u32,
                        num(4)?,
                        num(5)?,
                        num(6)? as u32,
                        num(7)?,
                        num(8)?,
                        text(9)?,
                    ));
                }
                // Address filters, which earlier builds kept: their files
                // go with the other leftovers at this open.
                Some("filter") => {}
                Some("blocks") => {
                    m.blocks = BlocksMeta {
                        first: num(1)?,
                        count: num(2)?,
                        dat_len: num(3)?,
                        tail: num(4)?,
                        dict: num(5)? == 1,
                    }
                }
                Some("codes") => {
                    m.codes = CodesMeta {
                        count: num(1)?,
                        dat_len: num(2)?,
                        dict: num(3)? == 1,
                    }
                }
                Some(_) => return Err(bad()),
            }
        }
        Ok(m)
    }

    fn render(&self) -> String {
        let mut s = format!(
            "{MANIFEST_MAGIC}\nnext_fid {}\nnext_dict {}\n",
            self.next_fid, self.next_dict
        );
        for (id, name) in &self.dicts {
            s += &format!("dict {id} {name}\n");
        }
        for (kind, id) in self.segdict.iter().enumerate() {
            s += &format!("segdict {kind} {id}\n");
        }
        for (kind, target) in self.pass.iter().enumerate() {
            if *target != 0 {
                s += &format!("pass {kind} {target}\n");
            }
        }
        if let Some(block) = self.rewinding {
            s += &format!("rewinding {block}\n");
        }
        for (kind, fid, dict, hi, records, name, first_key) in &self.base {
            s += &format!(
                "base {kind} {fid} {dict} {hi} {records} {name} {}\n",
                hex(&first_key[..key_len(*kind == 1)])
            );
        }
        for (kind, fid, dict, lo, hi, level, records, distinct, name) in &self.segs {
            s +=
                &format!("seg {kind} {fid} {dict} {lo} {hi} {level} {records} {distinct} {name}\n");
        }
        let b = &self.blocks;
        s += &format!(
            "blocks {} {} {} {} {}\n",
            b.first, b.count, b.dat_len, b.tail, b.dict as u8
        );
        s += &format!(
            "codes {} {} {}\n",
            self.codes.count, self.codes.dat_len, self.codes.dict as u8
        );
        s
    }

    fn write(&self, dir: &Path) -> Result<(), Error> {
        let tmp = dir.join(format!("{MANIFEST}.tmp"));
        write_file_synced(&tmp, self.render().as_bytes())?;
        std::fs::rename(&tmp, dir.join(MANIFEST))?;
        sync_dir(dir)
    }
}

fn dict_file(id: u32) -> String {
    format!("dict-{id:06}.dict")
}

/// Paces background IO (segment merges, base rewrites and merges of the
/// code table) to a byte rate, one budget for all of it. Time in which less was done than the rate
/// allows (the work was slower, or there was none) gives no credit beyond
/// [`THROTTLE_BURST`]: it is not made up for at the device's speed
/// afterwards. While lookups keep the device busy it waits altogether: see
/// [`LoadGate`].
struct Throttle<'a> {
    inner: &'a Inner,
    /// Whether this work no longer waits for the lookups, beside that none
    /// does while the delta is [`OVERDUE`].
    overdue: fn(&Inner) -> bool,
}

/// The IO a throttle lets through at once, as time at its rate.
const THROTTLE_BURST: Duration = Duration::from_millis(200);

impl<'a> Throttle<'a> {
    fn new(inner: &'a Inner) -> Self {
        Self {
            inner,
            overdue: |_| false,
        }
    }

    /// For merges of the code table: on a node that is never quiet the
    /// codes not in it yet would otherwise take ever more memory.
    fn of_codes(inner: &'a Inner) -> Self {
        Self {
            inner,
            overdue: |inner| inner.codes.save_overdue(),
        }
    }

    /// Account `bytes` of device IO, then wait as the pace requires.
    /// Returns an error once the store is closing.
    fn spend(&mut self, bytes: u64) -> Result<(), Error> {
        let rate = self.inner.opts.rewrite_bytes_per_sec;
        let until = (rate > 0.0).then(|| {
            // When the background IO accounted so far is paid for.
            let mut paid = self.inner.paced.lock().unwrap();
            let now = Instant::now();
            let from = (*paid).max(now.checked_sub(THROTTLE_BURST).unwrap_or(now));
            *paid = from + Duration::from_secs_f64(bytes as f64 / rate);
            *paid
        });
        loop {
            if self.inner.stop.load(Ordering::Relaxed) {
                return Err(Error::ArchiveV4("store is closing".into()));
            }
            let wait = until.map_or(Duration::ZERO, |until| {
                until.saturating_duration_since(Instant::now())
            });
            if wait.is_zero() {
                break;
            }
            std::thread::sleep(wait.min(Duration::from_millis(200)));
        }
        self.inner.wait_for_quiet(self.overdue)
    }
}

/// How often the lookups' rate of page reads is taken.
const GATE_SAMPLE: Duration = Duration::from_secs(1);
/// A delta this many times the size that starts a base rewrite no longer
/// waits for the lookups: on a node that is never quiet the rewrite would
/// otherwise never run, and the delta grow without end.
const OVERDUE: f64 = 2.0;

/// Whether a delta of `load` ([`Inner::delta_load`]) is due for a base
/// rewrite on a node whose jitter is `factor`: by its size, or by its
/// filters at the memory reserved for them divided by `factor` (the jitter
/// starts a rewrite below that limit, not above it).
fn rewrite_due_at((size, filters): (f64, f64), factor: f64) -> bool {
    size >= 1.0 || filters * factor >= 1.0
}

/// Whether a base rewrite of a delta of `load` no longer waits for the
/// lookups: the delta is [`OVERDUE`] times the size that starts one, or its
/// filters take all the memory reserved for them.
fn rewrite_overdue((size, filters): (f64, f64)) -> bool {
    size >= OVERDUE || filters >= 1.0
}

/// Whether lookups keep the device busy, judged by the pages they read from
/// outside the store's page cache (each one a `pread`, from the kernel's
/// page cache or the device). Background IO pauses as soon as a second of
/// lookups reads `limit` pages or more, and goes on once they have read
/// fewer for `quiet` without a break: the traffic of the archive nodes comes
/// in bursts of hours with lulls between, and a lull of a few minutes inside
/// a burst should not let a rewrite in.
pub(crate) struct LoadGate {
    limit: f64,
    quiet: Duration,
    /// The last sample: when, and the lookups' reads up to then.
    at: Instant,
    reads: u64,
    /// The rate of the last sample, pages a second.
    rate: f64,
    paused: bool,
    /// While paused: since when the rate has been below the limit.
    calm_since: Option<Instant>,
    /// While paused: that an overdue rewrite going on anyway was logged.
    overdue_noted: bool,
    /// The delta's [`Inner::delta_load`], and when it was taken: while
    /// lookups are busy every page of background IO asks, and it is a sum
    /// over every file.
    load: (f64, f64),
    load_at: Option<Instant>,
}

impl LoadGate {
    pub(crate) fn new(limit: f64, quiet: Duration, now: Instant, reads: u64) -> Self {
        Self {
            limit,
            quiet,
            at: now,
            reads,
            rate: 0.0,
            paused: false,
            calm_since: None,
            overdue_noted: false,
            load: (0.0, 0.0),
            load_at: None,
        }
    }

    /// Note that the lookups have read `reads` pages by `now`; whether
    /// background IO is to wait. Samples are taken a second apart at least;
    /// a first one after a long time without any covers all of it, and the
    /// next, a second later, sees the rate of the moment.
    pub(crate) fn observe(&mut self, now: Instant, reads: u64) -> bool {
        if self.limit <= 0.0 {
            return false;
        }
        let dt = now.saturating_duration_since(self.at);
        if dt < GATE_SAMPLE {
            return self.paused;
        }
        let from = self.at;
        self.rate = reads.saturating_sub(self.reads) as f64 / dt.as_secs_f64();
        (self.at, self.reads) = (now, reads);
        if self.rate >= self.limit {
            self.paused = true;
            self.calm_since = None;
        } else if self.paused {
            let since = *self.calm_since.get_or_insert(from);
            if now.saturating_duration_since(since) >= self.quiet {
                self.paused = false;
                self.calm_since = None;
                self.overdue_noted = false;
            }
        }
        self.paused
    }
}

/// The factor by which a host raises the delta that starts its base
/// rewrite: from 1 to `1 + jitter`, by a hash of `host`, so the same on
/// every start.
pub(crate) fn rewrite_factor(jitter: f64, host: &str) -> f64 {
    if jitter <= 0.0 {
        return 1.0;
    }
    // FNV-1a, stable across builds unlike the standard hasher, then a
    // finalizer: host names of one fleet differ in their last characters.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in host.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^= h >> 33;
    1.0 + jitter * (h >> 11) as f64 / (1u64 << 53) as f64
}

fn host_name() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; the name is cut at its NUL.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if r != 0 {
        return String::new();
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Give the calling thread the nice value `nice` (on Linux a thread's own):
/// background work then takes the CPU the requests leave.
fn lower_priority(nice: i32) {
    if nice <= 0 {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain system calls on the calling thread.
        let r = unsafe {
            let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
            libc::setpriority(libc::PRIO_PROCESS, tid, nice)
        };
        if r != 0 {
            warn!(
                target: "archive_v4",
                "could not lower the priority of {:?}: {}",
                std::thread::current().name(),
                std::io::Error::last_os_error()
            );
        }
    }
}

/// A page of the file being rewritten: as stored, decompressed, and its
/// first record and record count.
#[derive(Default)]
struct Ahead {
    stored: Vec<u8>,
    raw: Vec<u8>,
    key: Key64,
    block: u64,
    records: u64,
}

/// A zero-padded key.
#[derive(Clone, Copy)]
struct Key64([u8; 64]);

impl Default for Key64 {
    fn default() -> Self {
        Self([0; 64])
    }
}

impl std::ops::Deref for Key64 {
    type Target = [u8; 64];
    fn deref(&self) -> &[u8; 64] {
        &self.0
    }
}

impl Ahead {
    fn load(&mut self, src: &mut SeqReader, c: usize, storage: bool) -> Result<(), Error> {
        self.stored.clear();
        self.stored.extend_from_slice(src.stored(c)?);
        self.raw.clear();
        self.raw.extend_from_slice(src.page(c)?);
        let (key, block, records) = codec::first_record(&self.raw, storage)?;
        (self.key, self.block, self.records) = (Key64(key), block, records as u64);
        Ok(())
    }
}

/// Writes the base files of one rewrite, closing a file at the first key
/// boundary past the target size.
struct BaseOut<'a> {
    inner: &'a Inner,
    storage: bool,
    dict: Arc<Dict>,
    hi: u64,
    writer: Option<(u32, String, PageWriter)>,
    done: Vec<Arc<BaseFile>>,
    written: u64,
}

impl<'a> BaseOut<'a> {
    fn new(inner: &'a Inner, storage: bool, dict: Arc<Dict>, hi: u64) -> Self {
        Self {
            inner,
            storage,
            dict,
            hi,
            writer: None,
            done: Vec::new(),
            written: 0,
        }
    }

    fn bytes(&self) -> u64 {
        self.written + self.writer.as_ref().map_or(0, |w| w.2.bytes())
    }

    fn writer(&mut self) -> Result<&mut PageWriter, Error> {
        if self.writer.is_none() {
            let fid = self.inner.new_fid();
            let name = format!("base-{fid:08}-{}", kind_tag(self.storage as usize));
            let w = PageWriter::new(
                &self.inner.dir.join(&name),
                self.storage,
                &self.dict,
                self.inner.opts.base_level,
                None,
            )?;
            self.writer = Some((fid, name, w));
        }
        Ok(&mut self.writer.as_mut().unwrap().2)
    }

    /// Whether the open file is past its target size, so the next page
    /// should be added record by record to find a key boundary.
    fn wants_cut(&self) -> bool {
        self.writer
            .as_ref()
            .is_some_and(|w| w.2.bytes() >= self.inner.opts.base_file_bytes)
    }

    fn open_page_is_short(&self) -> bool {
        self.writer
            .as_ref()
            .is_some_and(|w| w.2.open_page_is_short())
    }

    fn add(&mut self, key: &[u8], block: u64, val: &Val) -> Result<(), Error> {
        if self.wants_cut() && self.writer.as_ref().unwrap().2.can_cut_before(key) {
            self.close()?;
        }
        self.writer()?.add(key, block, val)
    }

    fn copy_page(
        &mut self,
        first_key: &[u8],
        first_block: u64,
        stored: &[u8],
        records: u64,
    ) -> Result<(), Error> {
        self.writer()?
            .copy_page(first_key, first_block, stored, records)
    }

    fn close(&mut self) -> Result<(), Error> {
        let Some((fid, name, w)) = self.writer.take() else {
            return Ok(());
        };
        let path = self.inner.dir.join(&name);
        let opened = w.finish().and_then(|out| match out.first_key {
            Some(first_key) => PageFile::open(&path, fid, self.storage, self.dict.clone())
                .map(|file| Some((out, first_key, file))),
            None => Ok(None),
        });
        let (out, first_key, file) = match opened {
            Ok(Some(opened)) => opened,
            // Nothing in it, or it could not be finished: not a file to keep.
            Ok(None) => {
                remove_page_file(&path);
                return Ok(());
            }
            Err(e) => {
                remove_page_file(&path);
                return Err(e);
            }
        };
        self.written += out.bytes;
        self.done.push(Arc::new(BaseFile {
            file: Arc::new(file),
            name,
            hi: self.hi,
            records: out.records,
            first_key,
        }));
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Arc<BaseFile>>, Error> {
        if let Err(e) = self.close() {
            self.abort();
            return Err(e);
        }
        Ok(std::mem::take(&mut self.done))
    }

    /// Remove what was written, after a failure.
    fn abort(mut self) {
        if let Some((_, name, w)) = self.writer.take() {
            drop(w);
            remove_page_file(&self.inner.dir.join(name));
        }
        for b in &self.done {
            remove_page_file(&self.inner.dir.join(&b.name));
        }
    }
}

impl Inner {
    fn new_fid(&self) -> u32 {
        let mut st = self.state.lock().unwrap();
        st.next_fid += 1;
        st.next_fid - 1
    }

    fn check_failed(&self) -> Result<(), Error> {
        match &*self.failed.lock().unwrap() {
            Some(e) => Err(Error::ArchiveV4(format!("background work failed: {e}"))),
            None => Ok(()),
        }
    }

    /// Record the view in the manifest, then show it to readers. `side`:
    /// the appends to the block and code files that the view's `blocks` and
    /// `codes` stand for.
    fn publish(
        &self,
        st: &mut State,
        v: View,
        side: Option<(BlocksAppend, CodesAppend)>,
    ) -> Result<(), Error> {
        let mut m = ManifestData::empty();
        m.blocks = v.blocks;
        m.codes = v.codes;
        m.next_fid = st.next_fid;
        m.next_dict = st.next_dict;
        m.segdict = st.segdict;
        m.pass = st.pass;
        m.rewinding = st.rewinding;
        let mut used: HashSet<u32> = st.segdict.iter().copied().collect();
        for (kind, list) in v.base.iter().enumerate() {
            for b in list {
                used.insert(b.file.dict.id);
                m.base.push((
                    kind,
                    b.file.fid,
                    b.file.dict.id,
                    b.hi,
                    b.records,
                    b.name.clone(),
                    b.first_key,
                ));
            }
        }
        for (kind, list) in v.segs.iter().enumerate() {
            for s in list {
                used.insert(s.file.dict.id);
                m.segs.push((
                    kind,
                    s.file.fid,
                    s.file.dict.id,
                    s.lo,
                    s.hi,
                    s.level,
                    s.records,
                    s.distinct,
                    s.name.clone(),
                ));
            }
        }
        used.remove(&NO_DICT);
        let mut dropped = Vec::new();
        st.dicts.retain(|id, _| {
            let keep = used.contains(id) || *id == NO_DICT;
            if !keep {
                dropped.push(*id);
            }
            keep
        });
        let mut ids: Vec<u32> = used.into_iter().collect();
        ids.sort_unstable();
        m.dicts = ids.into_iter().map(|id| (id, dict_file(id))).collect();
        m.write(&self.dir)?;
        // Before the view that no longer has their memtable.
        if let Some((blocks, codes)) = side {
            self.blocks.publish(blocks)?;
            self.codes.publish(codes);
        }
        warn_codes_held(&self.opts, self.view.load().codes.count, v.codes.count);
        self.set_gauges(&v);
        self.view.store(Arc::new(v));
        for id in dropped {
            let _ = std::fs::remove_file(self.dir.join(dict_file(id)));
        }
        Ok(())
    }

    fn set_gauges(&self, v: &View) {
        let segs = v.segs.iter().flatten();
        M.segments.set(segs.clone().count() as f64);
        M.delta_bytes.set(
            (0..2)
                .flat_map(|k| v.delta(k))
                .map(|s| s.file.data_len())
                .sum::<u64>() as f64,
        );
        M.base_bytes.set(
            v.base
                .iter()
                .flatten()
                .map(|b| b.file.data_len())
                .sum::<u64>() as f64,
        );
        M.base_files.set(v.base.iter().flatten().count() as f64);
        M.index_bytes.set(index_bytes(v) as f64);
        M.segment_filter_bytes
            .set(segs.map(|s| s.bloom.mem_bytes()).sum::<u64>() as f64);
        M.codes.set(v.codes.count as f64);
        M.code_index_bytes.set(self.codes.mem_bytes() as f64);
        if let Some(d) = v.durable() {
            M.durable_block.set(d as f64);
        }
    }

    /// A stored dictionary under a new id.
    fn add_dict(&self, st: &mut State, raw: Vec<u8>) -> Result<Arc<Dict>, Error> {
        if raw.is_empty() {
            return Ok(st.dicts[&NO_DICT].clone());
        }
        let id = st.next_dict;
        st.next_dict += 1;
        write_file_synced(&self.dir.join(dict_file(id)), &raw)?;
        let d = Arc::new(Dict::new(id, raw));
        st.dicts.insert(id, d.clone());
        Ok(d)
    }

    fn page(&self, f: &PageFile, c: usize, reads: &mut u64) -> Result<Arc<[u8]>, Error> {
        let ck = ((f.fid as u64) << 32) | c as u64;
        match self.cache.get_value_or_guard(&ck, None) {
            GuardResult::Value(v) => Ok(v),
            GuardResult::Guard(g) => {
                let permit = IoReadGate::global().acquire();
                let page_res = f.read_page(c);
                drop(permit);
                let page = page_res?;
                *reads += 1;
                self.lookup_reads.fetch_add(1, Ordering::Relaxed);
                let _ = g.insert(page.clone());
                Ok(page)
            }
            GuardResult::Timeout => unreachable!("no timeout given"),
        }
    }

    fn finish_file_get(
        &self,
        f: &PageFile,
        mut c: usize,
        (mut look, mut next): (Look, Next),
        key: &[u8],
        h: u64,
        reads: &mut u64,
    ) -> Result<(Option<(u64, Val)>, u64), Error> {
        // "Unknown": the answer is only known to hold at `h` itself.
        let unknown = h.saturating_add(1);
        let (mut back, mut fwd) = (false, false);
        loop {
            match look {
                Look::Found(block, val) => {
                    let next = match next {
                        Next::At(b) => b,
                        Next::None => u64::MAX,
                        // The answer is the last record of its page: the
                        // index knows how the next page starts.
                        Next::PageEnd => f.index.continues_at(c, key).unwrap_or(u64::MAX),
                    };
                    return Ok((Some((block, val)), next.max(unknown)));
                }
                Look::Absent => {
                    let next = match next {
                        Next::At(b) => b,
                        Next::None => u64::MAX,
                        Next::PageEnd => unknown,
                    };
                    return Ok((None, next.max(unknown)));
                }
                // The index window of a page's first key is a prefix: when
                // another key shares it, the floor may be a neighbour.
                Look::BeforeFirst => {
                    if c == 0 || fwd {
                        return Ok((None, unknown));
                    }
                    c -= 1;
                    back = true;
                }
                Look::AfterLast => {
                    if back {
                        return Ok((None, unknown));
                    }
                    if !f.index.may_continue(c, key) {
                        // The next page starts with another key, unless it
                        // opens an index block with this very key, above `h`.
                        let next = f.index.starts_next_block(c, key).unwrap_or(u64::MAX);
                        return Ok((None, next.max(unknown)));
                    }
                    c += 1;
                    fwd = true;
                }
            }
            M.extra_pages.increment(1);
            let page = self.page(f, c, reads)?;
            (look, next) = codec::lookup(&page, f.storage, key, h)?;
        }
    }

    /// The greatest version `<= h` of `key` in one page file, and the block
    /// below which that answer holds as far as this file knows.
    fn file_get(
        &self,
        f: &PageFile,
        key: &[u8],
        h: u64,
        reads: &mut u64,
    ) -> Result<(Option<(u64, Val)>, u64), Error> {
        let Some(c) = f.index.floor(key, h) else {
            // Below the file's first record.
            let next = match f.index.first() {
                Some((first, block)) if first == key => block,
                _ => u64::MAX,
            };
            return Ok((None, next));
        };
        let page = self.page(f, c, reads)?;
        let looked = codec::lookup(&page, f.storage, key, h)?;
        self.finish_file_get(f, c, looked, key, h, reads)
    }

    fn get(&self, storage: bool, key: &[u8], h: u64) -> Result<Read, Error> {
        let v = self.view.load();
        let kind = storage as usize;
        let base = v.base_index(kind, key).map(|i| &v.base[kind][i]);
        let mut reads = 0u64;

        // Fast path for historical reads wholly covered by the base file:
        // when `h <= base.hi` and below every delta layer (segments above
        // `base.hi`, frozen memtable, active memtable), `found` can only come
        // from `base`. Checking `base` first avoids memtable shard locks and
        // segment bloom probes whenever `base` already knows a newer version
        // `<= delta_lo`, and otherwise scans delta blooms oldest-to-newest
        // stopping at the first hit.
        if let Some(base) = base.filter(|b| h <= b.hi) {
            let first_delta_seg = v.segs[kind].iter().position(|s| s.hi > base.hi);
            let delta_lo = first_delta_seg
                .map_or(u64::MAX, |i| v.segs[kind][i].lo)
                .min(
                    v.frozen
                        .as_ref()
                        .and_then(|m| m.span())
                        .map_or(u64::MAX, |s| s.0),
                )
                .min(v.active.span().map_or(u64::MAX, |s| s.0));
            if h < delta_lo {
                let (found, mut next) = self.file_get(&base.file, key, h, &mut reads)?;
                if next > delta_lo {
                    if let Some(i) = first_delta_seg {
                        for s in &v.segs[kind][i..] {
                            if s.lo >= next {
                                break;
                            }
                            if s.bloom.may_contain(key) {
                                next = s.lo;
                                break;
                            }
                        }
                    }
                    for mem in v
                        .frozen
                        .as_ref()
                        .into_iter()
                        .chain(std::iter::once(&v.active))
                    {
                        if mem.span().is_some_and(|(lo, _)| lo < next) {
                            next = next.min(mem.get(storage, key, h).next);
                        }
                    }
                }
                if found.is_none() && reads > 0 {
                    M.absent_page_reads.increment(reads);
                }
                return Ok(Read { found, next });
            }
        }

        let mut next = u64::MAX;
        for mem in std::iter::once(&v.active).chain(v.frozen.as_ref()) {
            let r = mem.get(storage, key, h);
            next = next.min(r.next);
            if r.found.is_some() {
                M.memtable_hits.increment(1);
                return Ok(Read {
                    found: r.found,
                    next,
                });
            }
        }
        for s in v.segs[kind].iter().rev() {
            if base.is_some_and(|b| s.hi <= b.hi) {
                // This segment and the older ones are in the base file.
                break;
            }
            if h < s.lo {
                // Wholly above the read height: a version here ends the
                // answer's span.
                if s.bloom.may_contain(key) {
                    next = next.min(s.lo);
                }
                continue;
            }
            if !s.bloom.may_contain(key) {
                continue;
            }
            M.segment_probes.increment(1);
            let (found, n) = self.file_get(&s.file, key, h, &mut reads)?;
            next = next.min(n);
            if found.is_some() {
                M.segment_hits.increment(1);
                return Ok(Read { found, next });
            }
        }
        let Some(base) = base else {
            if reads > 0 {
                M.absent_page_reads.increment(reads);
            }
            return Ok(Read { found: None, next });
        };
        let (found, n) = self.file_get(&base.file, key, h, &mut reads)?;
        next = next.min(n);
        if found.is_none() && reads > 0 {
            M.absent_page_reads.increment(reads);
        }
        Ok(Read { found, next })
    }

    fn get_many(
        self: &Arc<Self>,
        storage: bool,
        keys: &[&[u8]],
        h: u64,
    ) -> Result<Vec<Read>, Error> {
        match keys.len() {
            0 => return Ok(Vec::new()),
            1 => return Ok(vec![self.get(storage, keys[0], h)?]),
            _ => {}
        }

        struct UniqueKey<'a> {
            key: &'a [u8],
            order_start: usize,
            order_end: usize,
        }

        struct BaseLookupTask {
            u_idx: usize,
            base_idx: usize,
            page_idx: usize,
            prior_next: u64,
            prior_reads: u64,
            base_first: Option<(Option<usize>, u64)>,
        }

        struct PageGroup {
            base_idx: usize,
            page_idx: usize,
            task_start: usize,
            task_end: usize,
            page: Option<Arc<[u8]>>,
            reads: u64,
        }

        let mut order: Vec<usize> = (0..keys.len()).collect();
        order.sort_unstable_by(|&a, &b| keys[a].cmp(keys[b]));

        let mut unique: Vec<UniqueKey<'_>> = Vec::with_capacity(keys.len());
        let mut s = 0usize;
        while s < order.len() {
            let k = keys[order[s]];
            let mut e = s + 1;
            while e < order.len() && keys[order[e]] == k {
                e += 1;
            }
            unique.push(UniqueKey {
                key: k,
                order_start: s,
                order_end: e,
            });
            s = e;
        }

        let v = self.view.load();
        let kind = storage as usize;
        let klen = key_len(storage);
        let bases = &v.base[kind];
        let segs = &v.segs[kind];
        let mem_lo = v
            .frozen
            .as_ref()
            .and_then(|m| m.span())
            .map_or(u64::MAX, |sp| sp.0)
            .min(v.active.span().map_or(u64::MAX, |sp| sp.0));

        let tighten_delta_next =
            |mut next: u64, key: &[u8], first_delta_seg: Option<usize>, delta_lo: u64| -> u64 {
                if next > delta_lo {
                    if let Some(i) = first_delta_seg {
                        for seg in &segs[i..] {
                            if seg.lo >= next {
                                break;
                            }
                            if seg.bloom.may_contain(key) {
                                next = seg.lo;
                                break;
                            }
                        }
                    }
                    for mem in v
                        .frozen
                        .as_ref()
                        .into_iter()
                        .chain(std::iter::once(&v.active))
                    {
                        if mem.span().is_some_and(|(lo, _)| lo < next) {
                            next = next.min(mem.get(storage, key, h).next);
                        }
                    }
                }
                next
            };

        let mut unique_reads = vec![
            Read {
                found: None,
                next: u64::MAX,
            };
            unique.len()
        ];
        let mut base_tasks: Vec<BaseLookupTask> = Vec::with_capacity(unique.len());

        let mut base_cursor = 0usize;
        let mut cached_delta_meta: Option<(usize, Option<usize>, u64)> = None;

        'unique_keys: for (u_idx, uk) in unique.iter().enumerate() {
            if base_cursor < bases.len() && bases[base_cursor].first_key[..klen] <= *uk.key {
                base_cursor +=
                    bases[base_cursor..].partition_point(|b| b.first_key[..klen] <= *uk.key);
            }
            let base_idx = base_cursor.checked_sub(1);
            let base = base_idx.map(|bi| &bases[bi]);

            if let Some((bi, b)) = base_idx.zip(base).filter(|(_, b)| h <= b.hi) {
                let (first_delta_seg, delta_lo) = match cached_delta_meta {
                    Some((c_bi, fds, dlo)) if c_bi == bi => (fds, dlo),
                    _ => {
                        let fds = segs.iter().position(|seg| seg.hi > b.hi);
                        let dlo = fds.map_or(u64::MAX, |i| segs[i].lo).min(mem_lo);
                        cached_delta_meta = Some((bi, fds, dlo));
                        (fds, dlo)
                    }
                };
                if h < delta_lo {
                    match b.file.index.floor(uk.key, h) {
                        None => {
                            let next = match b.file.index.first() {
                                Some((first, block)) if first == uk.key => block,
                                _ => u64::MAX,
                            };
                            let next = tighten_delta_next(next, uk.key, first_delta_seg, delta_lo);
                            unique_reads[u_idx] = Read { found: None, next };
                        }
                        Some(page_idx) => {
                            base_tasks.push(BaseLookupTask {
                                u_idx,
                                base_idx: bi,
                                page_idx,
                                prior_next: u64::MAX,
                                prior_reads: 0,
                                base_first: Some((first_delta_seg, delta_lo)),
                            });
                        }
                    }
                    continue 'unique_keys;
                }
            }

            let mut next = u64::MAX;
            for mem in std::iter::once(&v.active).chain(v.frozen.as_ref()) {
                let r = mem.get(storage, uk.key, h);
                next = next.min(r.next);
                if r.found.is_some() {
                    M.memtable_hits.increment(1);
                    unique_reads[u_idx] = Read {
                        found: r.found,
                        next,
                    };
                    continue 'unique_keys;
                }
            }

            let mut reads = 0u64;
            for seg in segs.iter().rev() {
                if base.is_some_and(|b| seg.hi <= b.hi) {
                    break;
                }
                if h < seg.lo {
                    if seg.bloom.may_contain(uk.key) {
                        next = next.min(seg.lo);
                    }
                    continue;
                }
                if !seg.bloom.may_contain(uk.key) {
                    continue;
                }
                M.segment_probes.increment(1);
                let (found, n) = self.file_get(&seg.file, uk.key, h, &mut reads)?;
                next = next.min(n);
                if found.is_some() {
                    M.segment_hits.increment(1);
                    unique_reads[u_idx] = Read { found, next };
                    continue 'unique_keys;
                }
            }

            let Some((bi, b)) = base_idx.zip(base) else {
                if reads > 0 {
                    M.absent_page_reads.increment(reads);
                }
                unique_reads[u_idx] = Read { found: None, next };
                continue 'unique_keys;
            };

            match b.file.index.floor(uk.key, h) {
                None => {
                    let n = match b.file.index.first() {
                        Some((first, block)) if first == uk.key => block,
                        _ => u64::MAX,
                    };
                    if reads > 0 {
                        M.absent_page_reads.increment(reads);
                    }
                    unique_reads[u_idx] = Read {
                        found: None,
                        next: next.min(n),
                    };
                }
                Some(page_idx) => {
                    base_tasks.push(BaseLookupTask {
                        u_idx,
                        base_idx: bi,
                        page_idx,
                        prior_next: next,
                        prior_reads: reads,
                        base_first: None,
                    });
                }
            }
        }

        if !base_tasks.is_empty() {
            // Stable sort groups identical (base_idx, page_idx) targets while
            // keeping keys within each page strictly ascending even across rare
            // 8-byte window prefix ties.
            base_tasks.sort_by_key(|a| (a.base_idx, a.page_idx));

            let mut groups: Vec<PageGroup> = Vec::with_capacity(base_tasks.len());
            let mut uncached_reqs: Vec<UncachedPageReq> = Vec::new();
            let mut uncached_group_indices: Vec<usize> = Vec::new();

            let mut ts = 0usize;
            while ts < base_tasks.len() {
                let (bi, pi) = (base_tasks[ts].base_idx, base_tasks[ts].page_idx);
                let mut te = ts + 1;
                while te < base_tasks.len()
                    && base_tasks[te].base_idx == bi
                    && base_tasks[te].page_idx == pi
                {
                    te += 1;
                }
                let f = &bases[bi].file;
                let ck = ((f.fid as u64) << 32) | pi as u64;
                let cached = self.cache.get(&ck);
                if cached.is_none() {
                    uncached_reqs.push(UncachedPageReq {
                        file: f.clone(),
                        page_idx: pi,
                    });
                    uncached_group_indices.push(groups.len());
                }
                groups.push(PageGroup {
                    base_idx: bi,
                    page_idx: pi,
                    task_start: ts,
                    task_end: te,
                    page: cached,
                    reads: 0,
                });
                ts = te;
            }

            if !uncached_reqs.is_empty() {
                let fetched = PageReadPool::global().fetch_all(self, uncached_reqs);
                for (g_idx, (res, reads)) in uncached_group_indices.into_iter().zip(fetched) {
                    groups[g_idx].page = Some(res?);
                    groups[g_idx].reads = reads;
                }
            }

            let mut group_keys: Vec<&[u8]> = Vec::new();
            let mut group_looks: Vec<(Look, Next)> = Vec::new();
            for group in &groups {
                let f = &bases[group.base_idx].file;
                let page = group.page.as_ref().expect("page populated");
                let slice = &base_tasks[group.task_start..group.task_end];
                group_keys.clear();
                group_keys.extend(slice.iter().map(|t| unique[t.u_idx].key));
                codec::lookup_many_sorted(page, storage, &group_keys, h, &mut group_looks)?;

                let mut any_found_in_group = false;
                for (task, looked) in slice.iter().zip(group_looks.drain(..)) {
                    let key = unique[task.u_idx].key;
                    let mut extra_reads = 0u64;
                    let (found, mut next) =
                        self.finish_file_get(f, group.page_idx, looked, key, h, &mut extra_reads)?;
                    if let Some((first_delta_seg, delta_lo)) = task.base_first {
                        next = tighten_delta_next(next, key, first_delta_seg, delta_lo);
                    } else {
                        next = task.prior_next.min(next);
                    }
                    if found.is_some() {
                        any_found_in_group = true;
                    } else {
                        let absent_reads = task.prior_reads + extra_reads;
                        if absent_reads > 0 {
                            M.absent_page_reads.increment(absent_reads);
                        }
                    }
                    unique_reads[task.u_idx] = Read { found, next };
                }
                if !any_found_in_group && group.reads > 0 {
                    M.absent_page_reads.increment(group.reads);
                }
            }
        }

        let mut out = vec![
            Read {
                found: None,
                next: u64::MAX,
            };
            keys.len()
        ];
        for (uk, read) in unique.iter().zip(unique_reads) {
            for &orig_idx in &order[uk.order_start..uk.order_end] {
                out[orig_idx] = read;
            }
        }
        Ok(out)
    }

    // ---- writes ----

    /// Move the memtable aside to be flushed, if it has anything.
    fn freeze(&self) -> bool {
        let st = self.state.lock().unwrap();
        let v = self.view.load_full();
        if v.frozen.is_some() || v.active.is_empty() {
            return false;
        }
        let mut nv = (*v).clone();
        nv.frozen = Some(std::mem::take(&mut nv.active));
        self.view.store(Arc::new(nv));
        drop(st);
        true
    }

    /// Write the frozen memtable as one segment per kind and publish them.
    fn flush_frozen(&self) -> Result<bool, Error> {
        let v = self.view.load_full();
        let Some(mem) = v.frozen.clone() else {
            return Ok(false);
        };
        let started = Instant::now();
        // The segments cover the blocks applied to the memtable before it
        // was frozen, with or without versions; nothing was applied to it
        // since.
        let (lo, hi) = mem.span().expect("a frozen memtable has blocks");
        let write = |storage: bool| -> Result<Option<Arc<Seg>>, Error> {
            let kind = storage as usize;
            let distinct = mem.keys(storage) as u64;
            if distinct == 0 {
                return Ok(None);
            }
            let dict = self.segment_dict(kind, &mem)?;
            let fid = self.new_fid();
            let name = format!("seg-{fid:08}-{}", kind_tag(kind));
            let path = self.dir.join(&name);
            let written = (|| -> Result<Arc<Seg>, Error> {
                let mut w = PageWriter::new(&path, storage, &dict, SEGMENT_LEVEL, Some(distinct))?;
                mem.for_each_sorted(storage, |k, b, v| w.add(k, b, v))?;
                let out = w.finish()?;
                Ok(Arc::new(Seg {
                    file: Arc::new(PageFile::open(&path, fid, storage, dict.clone())?),
                    name: name.clone(),
                    lo,
                    hi,
                    level: 0,
                    records: out.records,
                    distinct: out.distinct,
                    bloom: out.bloom.expect("asked for"),
                }))
            })();
            if written.is_err() {
                remove_page_file(&path);
            }
            written.map(Some)
        };
        let (a, s) = std::thread::scope(|scope| {
            let a = scope.spawn(|| write(false));
            let s = write(true);
            (a.join().expect("segment writer panicked"), s)
        });
        let new: Vec<Arc<Seg>> = [a?, s?].into_iter().flatten().collect();
        // Every block after the last one the block files hold, up to the
        // memtable's last: a block without an info is written as absent.
        let first = self.blocks.meta().last().map_or(lo, |last| last + 1);
        let mut recs: Vec<BlockRec> = Vec::new();
        let absent: BlockRec = ([0u8; 32], Arc::from(&[][..]));
        for (number, rec) in mem.blocks_in(first, hi + 1) {
            recs.resize((number - first) as usize, absent.clone());
            recs.push(rec);
        }
        if first <= hi {
            recs.resize((hi + 1 - first) as usize, absent);
        }
        // The first blocks a store gets choose the dictionary of its block
        // chunks, and the codes it holds, once they are many, that of its
        // code.
        {
            let infos: Vec<&[u8]> = recs.iter().map(|rec| &rec.1[..]).collect();
            self.adopt_dicts(self.blocks.train(&infos)?, self.codes.train_from_stored()?)?;
        }
        let blocks = self.blocks.append(first, &recs, side::LEVEL_SLOW)?;
        let codes = mem.codes();
        let codes = self.codes.append(
            codes.iter().map(|(hash, code)| (hash, &code[..])),
            side::LEVEL_SLOW,
        )?;
        sync_dir(&self.dir)?;
        let versions = mem.versions();
        {
            let mut st = self.state.lock().unwrap();
            let mut nv = (*self.view.load_full()).clone();
            for seg in new {
                nv.segs[seg.file.storage as usize].push(seg);
            }
            nv.frozen = None;
            nv.blocks = blocks.meta;
            nv.codes = codes.meta;
            self.publish(&mut st, nv, Some((blocks, codes)))?;
        }
        *self.merge_lock.lock().unwrap() = true;
        self.merge_cv.notify_all();
        *self.code_lock.lock().unwrap() = true;
        self.code_cv.notify_all();
        M.flushes.increment(1);
        info!(
            target: "archive_v4",
            "flushed blocks {lo}..={hi}: {versions} versions in {:.1}s",
            started.elapsed().as_secs_f64()
        );
        let _g = self.flush_lock.lock().unwrap();
        self.flush_cv.notify_all();
        Ok(true)
    }

    /// Record the dictionaries just trained for the block and code files.
    fn adopt_dicts(
        &self,
        blocks: Option<BlocksAppend>,
        codes: Option<CodesAppend>,
    ) -> Result<(), Error> {
        if blocks.is_none() && codes.is_none() {
            return Ok(());
        }
        let blocks = match blocks {
            Some(dict) => dict,
            None => self.blocks.append(0, &[], side::LEVEL)?,
        };
        let codes = match codes {
            Some(dict) => dict,
            None => self.codes.append([], side::LEVEL)?,
        };
        let mut st = self.state.lock().unwrap();
        let mut nv = (*self.view.load_full()).clone();
        nv.blocks = blocks.meta;
        nv.codes = codes.meta;
        self.publish(&mut st, nv, Some((blocks, codes)))
    }

    /// The dictionary for a new segment of `kind`: the store's, or one
    /// trained on this memtable if it has none yet and there is enough data.
    fn segment_dict(&self, kind: usize, mem: &Mem) -> Result<Arc<Dict>, Error> {
        {
            let st = self.state.lock().unwrap();
            if st.segdict[kind] != NO_DICT {
                return Ok(st.dicts[&st.segdict[kind]].clone());
            }
        }
        let storage = kind == 1;
        let mut recs: Vec<Rec> = Vec::new();
        let k = key_len(storage);
        // (Sorted iteration is the only one a memtable has; the first flush
        // of a store walks it twice.)
        mem.for_each_sorted(storage, |key, block, val| {
            if recs.len() < 400_000 {
                let mut kk = [0u8; 64];
                kk[..k].copy_from_slice(key);
                recs.push(Rec {
                    key: kk,
                    block,
                    val: *val,
                });
            }
            Ok(())
        })?;
        let raw = file::train_dict(storage, recs.chunks(600).step_by(2));
        let mut st = self.state.lock().unwrap();
        let dict = self.add_dict(&mut st, raw)?;
        // Recorded in the manifest with the segment that uses it.
        st.segdict[kind] = dict.id;
        Ok(dict)
    }

    /// One size-tiered merge: the oldest `tiers` adjacent segments of the
    /// lowest level that has that many become one segment of the next.
    fn merge_step(&self) -> Result<bool, Error> {
        let _one = self.merging.lock().unwrap();
        let v = self.view.load_full();
        let pass = self.state.lock().unwrap().pass;
        for kind in 0..2 {
            let list = &v.segs[kind];
            let mut levels: Vec<u32> = list.iter().map(|s| s.level).collect();
            levels.sort_unstable();
            levels.dedup();
            for level in levels {
                // Segments are ordered by time; only neighbours merge, or
                // the result would overlap what lies between them. While a
                // base rewrite pass is under way, not across the block it
                // folds up to: the pass ends by dropping the segments up to
                // there, and one merged with later ones would stay, with
                // most of the delta in it.
                let Some(at) = (0..list.len()).find(|&i| {
                    i + self.opts.tiers <= list.len() && {
                        let group = &list[i..i + self.opts.tiers];
                        let target = pass[kind];
                        group.iter().all(|s| s.level == level)
                            && (target == 0
                                || group.iter().all(|s| s.hi <= target)
                                || group.iter().all(|s| s.hi > target))
                    }
                }) else {
                    continue;
                };
                let picked: Vec<Arc<Seg>> = list[at..at + self.opts.tiers].to_vec();
                self.merge_segments(kind, &picked, level + 1)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn merge_segments(&self, kind: usize, picked: &[Arc<Seg>], level: u32) -> Result<(), Error> {
        let started = Instant::now();
        let storage = kind == 1;
        let k = key_len(storage);
        let dict = {
            let st = self.state.lock().unwrap();
            st.dicts[&st.segdict[kind]].clone()
        };
        let fid = self.new_fid();
        let name = format!("seg-{fid:08}-{}", kind_tag(kind));
        let path = self.dir.join(&name);
        let cap: u64 = picked.iter().map(|s| s.distinct).sum();
        let result = (|| -> Result<Arc<Seg>, Error> {
            let mut w = PageWriter::new(&path, storage, &dict, SEGMENT_LEVEL, Some(cap))?;
            let inputs = picked
                .iter()
                .map(|s| Cursor::new(s.file.clone(), None, None, 0, u64::MAX))
                .collect();
            let mut it = MergeIter::new(inputs)?;
            let mut throttle = Throttle::new(self);
            let (mut n, mut spent) = (0u64, 0u64);
            while let Some(r) = it.next()? {
                w.add(&r.key[..k], r.block, &r.val)?;
                n += 1;
                if n % 4096 == 0 {
                    // Also where a closing store is noticed.
                    let now = it.io_bytes() + w.bytes();
                    throttle.spend(now - spent)?;
                    spent = now;
                }
            }
            let out = w.finish()?;
            sync_dir(&self.dir)?;
            Ok(Arc::new(Seg {
                file: Arc::new(PageFile::open(&path, fid, storage, dict.clone())?),
                name: name.clone(),
                lo: picked.iter().map(|s| s.lo).min().unwrap(),
                hi: picked.iter().map(|s| s.hi).max().unwrap(),
                level,
                records: out.records,
                distinct: out.distinct,
                bloom: out.bloom.expect("asked for"),
            }))
        })();
        let seg = match result {
            Ok(seg) => seg,
            Err(e) => {
                remove_page_file(&path);
                return Err(e);
            }
        };
        let in_bytes: u64 = picked.iter().map(|s| s.file.data_len()).sum();
        let (records, out_bytes) = (seg.records, seg.file.data_len());
        {
            let mut st = self.state.lock().unwrap();
            let mut nv = (*self.view.load_full()).clone();
            let ids: Vec<u32> = picked.iter().map(|s| s.file.fid).collect();
            // A base rewrite may have dropped some of the inputs meanwhile;
            // the merged segment then stands for those that are left.
            let Some(at) = nv.segs[kind].iter().position(|s| ids.contains(&s.file.fid)) else {
                drop(st);
                remove_page_file(&path);
                return Ok(());
            };
            nv.segs[kind].retain(|s| !ids.contains(&s.file.fid));
            nv.segs[kind].insert(at, seg);
            self.publish(&mut st, nv, None)?;
        }
        for s in picked {
            remove_page_file(&self.dir.join(&s.name));
        }
        M.merges.increment(1);
        info!(
            target: "archive_v4",
            "merged {} {} segments into level {level}: {records} versions, {:.2} -> {:.2} GiB, {:.1}s",
            picked.len(),
            if storage { "storage" } else { "account" },
            in_bytes as f64 / (1u64 << 30) as f64,
            out_bytes as f64 / (1u64 << 30) as f64,
            started.elapsed().as_secs_f64()
        );
        Ok(())
    }

    /// Fold the delta into the base range of `old` (`None`: this kind has
    /// no base yet, the range is everything). Pages no delta version falls
    /// into are copied as stored. Returns the number of files written.
    fn rewrite_range(
        &self,
        kind: usize,
        old: Option<&Arc<BaseFile>>,
        throttle: &mut Throttle,
    ) -> Result<usize, Error> {
        let started = Instant::now();
        let storage = kind == 1;
        let k = key_len(storage);
        let v = self.view.load_full();
        // The range of the file, by the files around it now.
        let (lo, hi) = match old {
            None => (None, None),
            Some(old) => {
                let Some(i) = v.base[kind].iter().position(|b| b.file.fid == old.file.fid) else {
                    return Ok(0);
                };
                (
                    (i > 0).then_some(old.first_key),
                    v.base[kind].get(i + 1).map(|b| b.first_key),
                )
            }
        };
        let from = old.map_or(0, |o| o.hi + 1);
        let segs: Vec<Arc<Seg>> = v.segs[kind]
            .iter()
            .filter(|s| s.hi >= from)
            .cloned()
            .collect();
        let Some(new_hi) = segs.iter().map(|s| s.hi).max() else {
            return Ok(0);
        };
        // The rewrite of a file takes long: it keeps its inputs, not the
        // memtables and every other file of this moment.
        drop(v);
        let dict = match old {
            // The old file's dictionary, so that its pages can be copied.
            Some(old) => old.file.dict.clone(),
            None => {
                let st = self.state.lock().unwrap();
                st.dicts[&st.segdict[kind]].clone()
            }
        };
        let mut delta = MergeIter::new(
            segs.iter()
                .map(|s| Cursor::new(s.file.clone(), lo, hi, from, u64::MAX))
                .collect(),
        )?;
        let mut out = BaseOut::new(self, storage, dict, new_hi);
        let mut stats = (0u64, 0u64, 0u64); // pages copied, pages merged, delta versions
        let result = (|| -> Result<(), Error> {
            let lt = |a: &([u8; 64], u64), key: &[u8], block: u64| (&a.0[..k], a.1) < (key, block);
            let mut spent = 0u64;
            let Some(old) = old else {
                while let Some(r) = delta.next()? {
                    out.add(&r.key[..k], r.block, &r.val)?;
                    stats.2 += 1;
                    if stats.2 % 4096 == 0 {
                        let now = delta.io_bytes() + out.bytes();
                        throttle.spend(now - spent)?;
                        spent = now;
                    }
                }
                return Ok(());
            };
            let mut src = SeqReader::new(old.file.clone());
            let n = old.file.index.pages();
            let mut recs: Vec<Rec> = Vec::new();
            // The page being placed and the one after it, whose first record
            // bounds the delta versions that fall into this one.
            let (mut cur, mut ahead) = (Ahead::default(), Ahead::default());
            if n > 0 {
                cur.load(&mut src, 0, storage)?;
                // Delta versions before the first base page.
                while delta
                    .peek()
                    .is_some_and(|d| lt(&d, &cur.key[..k], cur.block))
                {
                    let r = delta.next()?.expect("peeked");
                    out.add(&r.key[..k], r.block, &r.val)?;
                    stats.2 += 1;
                }
            }
            for c in 0..n {
                let bound = if c + 1 < n {
                    ahead.load(&mut src, c + 1, storage)?;
                    Some((*ahead.key, ahead.block))
                } else {
                    None
                };
                let touched = match (&bound, delta.peek()) {
                    (_, None) => false,
                    (None, Some(_)) => true,
                    (Some((nk, nb)), Some(d)) => lt(&d, &nk[..k], *nb),
                };
                // A short open page absorbs this one instead of being cut
                // short; a file past its size needs records to find where
                // it may end.
                if !touched && !out.open_page_is_short() && !out.wants_cut() {
                    out.copy_page(&cur.key[..k], cur.block, &cur.stored, cur.records)?;
                    stats.0 += 1;
                } else {
                    stats.1 += 1;
                    recs.clear();
                    codec::for_each(&cur.raw, storage, |key, block, val| {
                        let mut kk = [0u8; 64];
                        kk[..k].copy_from_slice(key);
                        recs.push(Rec {
                            key: kk,
                            block,
                            val,
                        });
                    })?;
                    let mut i = 0usize;
                    loop {
                        let d = delta
                            .peek()
                            .filter(|d| bound.as_ref().is_none_or(|b| lt(d, &b.0[..k], b.1)));
                        let take_base = match (recs.get(i), d) {
                            (None, None) => break,
                            (Some(_), None) => true,
                            (None, Some(_)) => false,
                            (Some(r), Some(d)) => (&r.key[..k], r.block) < (&d.0[..k], d.1),
                        };
                        if take_base {
                            let r = &recs[i];
                            out.add(&r.key[..k], r.block, &r.val)?;
                            i += 1;
                        } else {
                            let r = delta.next()?.expect("peeked");
                            out.add(&r.key[..k], r.block, &r.val)?;
                            stats.2 += 1;
                        }
                    }
                }
                std::mem::swap(&mut cur, &mut ahead);
                let now = src.io_bytes + delta.io_bytes() + out.bytes();
                throttle.spend(now - spent)?;
                spent = now;
            }
            while let Some(r) = delta.next()? {
                out.add(&r.key[..k], r.block, &r.val)?;
                stats.2 += 1;
            }
            Ok(())
        })();
        if let Err(e) = result {
            out.abort();
            return Err(e);
        }
        let out_bytes = out.bytes();
        let files = out.finish()?;
        let n_files = files.len();
        let mut dropped_segs = Vec::new();
        // Files that do not get into the manifest are not left behind.
        let unlisted: Vec<String> = files.iter().map(|b| b.name.clone()).collect();
        let discard = |e: Error| {
            for name in &unlisted {
                remove_page_file(&self.dir.join(name));
            }
            e
        };
        sync_dir(&self.dir).map_err(discard)?;
        {
            let mut st = self.state.lock().unwrap();
            let mut nv = (*self.view.load_full()).clone();
            match old {
                Some(old) => {
                    let at = nv.base[kind]
                        .iter()
                        .position(|b| b.file.fid == old.file.fid)
                        .ok_or_else(|| discard(corrupt("base file vanished during its rewrite")))?;
                    nv.base[kind].splice(at..at + 1, files);
                }
                None => nv.base[kind] = files,
            }
            // Segments every base file of the kind now holds are done.
            if let Some(min_hi) = nv.base[kind].iter().map(|b| b.hi).min() {
                nv.segs[kind].retain(|s| {
                    let keep = s.hi > min_hi;
                    if !keep {
                        dropped_segs.push(s.clone());
                    }
                    keep
                });
            }
            // A manifest that failed to be written may still be the one the
            // next open finds: the new files stay for it to sort out.
            self.publish(&mut st, nv, None)?;
        }
        if let Some(old) = old {
            remove_page_file(&self.dir.join(&old.name));
        }
        for s in &dropped_segs {
            remove_page_file(&self.dir.join(&s.name));
        }
        M.rewrites.increment(1);
        M.rewrite_bytes.increment(out_bytes);
        info!(
            target: "archive_v4",
            "rewrote {} base {}: through block {new_hi}, {} pages copied, {} merged, {} delta versions, {:.2} -> {:.2} GiB in {n_files} files, {:.0}s",
            if storage { "storage" } else { "account" },
            old.map_or("(new)".to_string(), |o| o.name.clone()),
            stats.0,
            stats.1,
            stats.2,
            old.map_or(0, |o| o.file.data_len()) as f64 / (1u64 << 30) as f64,
            out_bytes as f64 / (1u64 << 30) as f64,
            started.elapsed().as_secs_f64()
        );
        Ok(n_files)
    }

    /// Fold every segment now present into the base, file by file. The
    /// block a pass folds up to is recorded when it starts: a pass that was
    /// cut short (the node stopped) is taken up with that block, and leaves
    /// the files it had rewritten alone. Without it they would all be
    /// behind the segments flushed since, and a node that restarts more
    /// often than a pass takes would never finish one.
    fn rewrite_pass(&self) -> Result<(), Error> {
        let _one = self.rewriting.lock().unwrap();
        let mut throttle = Throttle::new(self);
        // The block each kind is folded up to; 0: nothing to do there.
        let mut targets = [0u64; 2];
        for (kind, target) in targets.iter_mut().enumerate() {
            let v = self.view.load_full();
            let Some(newest) = v.segs[kind].iter().map(|s| s.hi).max() else {
                self.set_pass(kind, 0)?;
                continue;
            };
            if v.base[kind].is_empty() {
                self.rewrite_range(kind, None, &mut throttle)?;
                continue;
            }
            let recorded = self.state.lock().unwrap().pass[kind];
            // A recorded block above every segment is from before a rewind.
            *target = if recorded != 0 && recorded <= newest {
                recorded
            } else {
                self.set_pass(kind, newest)?;
                newest
            };
        }
        // The file furthest behind first, of either kind: a segment is
        // dropped when every file of its kind holds it, so the files behind
        // are what the oldest segments wait for. One pass after another
        // then goes round the base in the same order, and drops segments as
        // it goes.
        let mut stuck: HashSet<u32> = HashSet::new();
        loop {
            let v = self.view.load_full();
            let next = (0..2)
                .flat_map(|kind| v.base[kind].iter().map(move |b| (kind, b)))
                .filter(|(kind, b)| b.hi < targets[*kind] && !stuck.contains(&b.file.fid))
                .min_by_key(|(kind, b)| (b.hi, *kind));
            let Some((kind, b)) = next.map(|(kind, b)| (kind, b.clone())) else {
                break;
            };
            drop(v);
            if self.rewrite_range(kind, Some(&b), &mut throttle)? == 0 {
                // Nothing to fold into it after all.
                stuck.insert(b.file.fid);
            }
        }
        for kind in 0..2 {
            self.set_pass(kind, 0)?;
        }
        Ok(())
    }

    /// Record that a rewind to `block` is under way, or (`None`) over.
    fn set_rewinding(&self, block: Option<u64>) -> Result<(), Error> {
        let mut st = self.state.lock().unwrap();
        if st.rewinding == block {
            return Ok(());
        }
        st.rewinding = block;
        let v = (*self.view.load_full()).clone();
        self.publish(&mut st, v, None)
    }

    /// Segment `seg` without its versions after `block`, as a new segment;
    /// `None` if none is left.
    fn trim_segment(
        &self,
        kind: usize,
        seg: &Arc<Seg>,
        block: u64,
    ) -> Result<Option<Arc<Seg>>, Error> {
        let storage = kind == 1;
        let k = key_len(storage);
        let dict = seg.file.dict.clone();
        let fid = self.new_fid();
        let name = format!("seg-{fid:08}-{}", kind_tag(kind));
        let path = self.dir.join(&name);
        let written = (|| -> Result<Option<Arc<Seg>>, Error> {
            let mut w = PageWriter::new(&path, storage, &dict, SEGMENT_LEVEL, Some(seg.distinct))?;
            let mut cursor = Cursor::new(seg.file.clone(), None, None, 0, block);
            while let Some(r) = cursor.next()? {
                w.add(&r.key[..k], r.block, &r.val)?;
            }
            let out = w.finish()?;
            if out.records == 0 {
                return Ok(None);
            }
            sync_dir(&self.dir)?;
            Ok(Some(Arc::new(Seg {
                file: Arc::new(PageFile::open(&path, fid, storage, dict.clone())?),
                name: name.clone(),
                lo: seg.lo,
                hi: block,
                level: seg.level,
                records: out.records,
                distinct: out.distinct,
                bloom: out.bloom.expect("asked for"),
            })))
        })();
        if !matches!(written, Ok(Some(_))) {
            remove_page_file(&path);
        }
        written
    }

    /// Base file `old` without its versions after `block`, as new files
    /// that hold the history up to `block`.
    fn trim_base(
        &self,
        kind: usize,
        old: &Arc<BaseFile>,
        block: u64,
    ) -> Result<Vec<Arc<BaseFile>>, Error> {
        let storage = kind == 1;
        let k = key_len(storage);
        let mut out = BaseOut::new(self, storage, old.file.dict.clone(), block);
        let mut cursor = Cursor::new(old.file.clone(), None, None, 0, block);
        let result = (|| -> Result<(), Error> {
            while let Some(r) = cursor.next()? {
                out.add(&r.key[..k], r.block, &r.val)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            out.abort();
            return Err(e);
        }
        let files = out.finish()?;
        sync_dir(&self.dir)?;
        Ok(files)
    }

    /// Record the block the rewrite pass of `kind` folds up to (0: none).
    fn set_pass(&self, kind: usize, target: u64) -> Result<(), Error> {
        let mut st = self.state.lock().unwrap();
        if st.pass[kind] == target {
            return Ok(());
        }
        st.pass[kind] = target;
        let v = (*self.view.load_full()).clone();
        self.publish(&mut st, v, None)
    }

    /// Whether the delta has grown enough for a base rewrite.
    fn rewrite_due(&self) -> bool {
        rewrite_due_at(self.delta_load(), self.rewrite_factor)
    }

    /// The delta's size against the size that starts a base rewrite on this
    /// node (1 at that size, 2 at twice it), and the memory of its filters
    /// against `delta_filter_bytes`, which is reserved for them; 0 and 0
    /// without a delta.
    fn delta_load(&self) -> (f64, f64) {
        let v = self.view.load();
        let delta: u64 = (0..2)
            .flat_map(|k| v.delta(k))
            .map(|s| s.file.data_len())
            .sum();
        if delta == 0 {
            return (0.0, 0.0);
        }
        let base: u64 = v.base.iter().flatten().map(|b| b.file.data_len()).sum();
        let filters: u64 = v.segs.iter().flatten().map(|s| s.bloom.mem_bytes()).sum();
        let at_size = (self.opts.delta_min_bytes.max(1) as f64)
            .max(base as f64 * self.opts.delta_ratio)
            * self.rewrite_factor;
        let by_filters = if self.opts.delta_filter_bytes > 0 {
            filters as f64 / self.opts.delta_filter_bytes as f64
        } else {
            f64::INFINITY
        };
        (delta as f64 / at_size, by_filters)
    }

    /// Wait while lookups keep the device busy ([`LoadGate`]), unless the
    /// delta is [`OVERDUE`] or the work itself is, by `overdue`. Returns an
    /// error once the store is closing.
    fn wait_for_quiet(&self, overdue: fn(&Inner) -> bool) -> Result<(), Error> {
        let mut waiting = false;
        let result = loop {
            if self.stop.load(Ordering::Relaxed) {
                break Err(Error::ArchiveV4("store is closing".into()));
            }
            let mut gate = self.gate.lock().unwrap();
            // Under the lock: a count taken before another thread's sample
            // would be behind it.
            let reads = self.lookup_reads.load(Ordering::Relaxed);
            let was = gate.paused;
            let busy = gate.observe(Instant::now(), reads);
            if busy != was {
                if busy {
                    info!(
                        target: "archive_v4",
                        "background IO paused: lookups read {:.0} pages/s (pause at {:.0})",
                        gate.rate, gate.limit
                    );
                } else {
                    info!(
                        target: "archive_v4",
                        "background IO resumed: lookups below {:.0} pages/s for {:.0}s",
                        gate.limit,
                        gate.quiet.as_secs_f64()
                    );
                }
            }
            if !busy || overdue(self) {
                break Ok(());
            }
            let now = Instant::now();
            if gate
                .load_at
                .is_none_or(|at| now.saturating_duration_since(at) >= GATE_SAMPLE)
            {
                gate.load = self.delta_load();
                gate.load_at = Some(now);
            }
            let (size, filters) = gate.load;
            if rewrite_overdue((size, filters)) {
                if !gate.overdue_noted {
                    gate.overdue_noted = true;
                    warn!(
                        target: "archive_v4",
                        "background IO goes on although lookups read {:.0} pages/s: the delta is {size:.1} times the size that starts a base rewrite, its filters {:.0} % of the memory reserved for them",
                        gate.rate,
                        filters * 100.0
                    );
                }
                break Ok(());
            }
            drop(gate);
            if !waiting {
                waiting = true;
                self.gate_waiters.fetch_add(1, Ordering::Relaxed);
            }
            // Every round: the last waiter that leaves may set it to 0 just
            // after this one came.
            M.background_paused.set(1.0);
            std::thread::sleep(GATE_SAMPLE);
        };
        if waiting && self.gate_waiters.fetch_sub(1, Ordering::Relaxed) == 1 {
            M.background_paused.set(0.0);
        }
        result
    }

    // ---- background threads ----

    fn fail(&self, what: &str, e: Error) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        error!(target: "archive_v4", "{what} failed: {e}");
        *self.failed.lock().unwrap() = Some(format!("{what}: {e}"));
        let _g = self.flush_lock.lock().unwrap();
        self.flush_cv.notify_all();
    }

    /// Flushes frozen memtables and merges segments.
    fn flusher(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.flush_frozen() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => return self.fail("memtable flush", e),
            }
            M.page_cache_usage_bytes.set(self.cache.weight() as f64);
            let g = self.flush_lock.lock().unwrap();
            if self.view.load().frozen.is_none() && !self.stop.load(Ordering::Relaxed) {
                let _ = self.flush_cv.wait_timeout(g, Duration::from_secs(5));
            }
        }
    }

    /// Merges segments. Not on the flusher's thread: a merge is paced and
    /// may take long, and a memtable must not wait for it to be written.
    fn merger(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.merge_step() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    // A merge can be retried; a failed one leaves the
                    // segments as they were.
                    if !self.stop.load(Ordering::Relaxed) {
                        warn!(target: "archive_v4", "segment merge failed: {e}");
                    }
                }
            }
            let mut woken = self.merge_lock.lock().unwrap();
            if !*woken && !self.stop.load(Ordering::Relaxed) {
                woken = self
                    .merge_cv
                    .wait_timeout(woken, Duration::from_secs(5))
                    .unwrap()
                    .0;
            }
            *woken = false;
        }
    }

    /// Saves the table of the codes. Not on the thread of the segment
    /// merges: either may take long, and wait for the lookups.
    fn code_saver(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.save_codes() {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    if !self.stop.load(Ordering::Relaxed) {
                        warn!(
                            target: "archive_v4",
                            "saving the code table failed, its new codes stay in memory: {e}"
                        );
                    }
                }
            }
            let mut woken = self.code_lock.lock().unwrap();
            if !*woken && !self.stop.load(Ordering::Relaxed) {
                woken = self
                    .code_cv
                    .wait_timeout(woken, Duration::from_secs(5))
                    .unwrap()
                    .0;
            }
            *woken = false;
        }
    }

    /// Add the codes after the saved table to it when they are enough, at
    /// the pace of the background IO; whether it was done.
    fn save_codes(&self) -> Result<bool, Error> {
        self.codes
            .save(&|bytes| Throttle::of_codes(self).spend(bytes))
    }

    /// Rewrites the base.
    fn rewriter(&self) {
        while !self.stop.load(Ordering::Relaxed) {
            if self.rewrite_due() {
                if let Err(e) = self.rewrite_pass() {
                    if !self.stop.load(Ordering::Relaxed) {
                        warn!(target: "archive_v4", "base rewrite failed, will retry: {e}");
                    }
                }
            }
            let mut woken = self.rewrite_lock.lock().unwrap();
            if !*woken && !self.stop.load(Ordering::Relaxed) {
                woken = self
                    .rewrite_cv
                    .wait_timeout(woken, self.opts.rewrite_check)
                    .unwrap()
                    .0;
            }
            *woken = false;
        }
    }

    /// Periodically persists the hot-page coordinates of the page cache so an
    /// unclean restart still recovers a warm cache.
    fn snapshotter(&self) {
        if self.opts.page_cache_snapshot_path.is_none() {
            return;
        }
        while !self.stop.load(Ordering::Relaxed) {
            let mut woken = self.snapshot_wake_lock.lock().unwrap();
            if !*woken && !self.stop.load(Ordering::Relaxed) {
                woken = self
                    .snapshot_wake_cv
                    .wait_timeout(woken, HOT_PAGES_SNAPSHOT_INTERVAL)
                    .unwrap()
                    .0;
            }
            *woken = false;
            drop(woken);
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            self.save_page_cache_snapshot("periodic");
        }
    }

    fn collect_live_hot_pages(&self) -> (Vec<HotFilePages>, usize, u64, u64) {
        let v = self.view.load();
        let live: HashMap<u32, &Arc<PageFile>> = v
            .base
            .iter()
            .flatten()
            .map(|b| (b.file.fid, &b.file))
            .chain(v.segs.iter().flatten().map(|s| (s.file.fid, &s.file)))
            .collect();

        let mut live_entries: Vec<(u64, u64)> = self
            .cache
            .iter()
            .filter_map(|(ck, val)| {
                let fid = (ck >> 32) as u32;
                let page = ck as u32;
                let ok = live
                    .get(&fid)
                    .is_some_and(|f| (page as usize) < f.index.pages());
                ok.then(|| (ck, PageWeighter.weight(&ck, &val)))
            })
            .collect();
        live_entries.sort_unstable_by_key(|&(ck, _)| ck);
        live_entries.dedup_by_key(|(ck, _)| *ck);
        let live_weight: u64 = live_entries.iter().map(|&(_, w)| w).sum();

        let mut sections: Vec<HotFilePages> = Vec::new();
        let mut i = 0usize;
        while i < live_entries.len() {
            let fid = (live_entries[i].0 >> 32) as u32;
            let file = live[&fid];
            let start = i;
            while i < live_entries.len() && (live_entries[i].0 >> 32) as u32 == fid {
                i += 1;
            }
            let pages: Vec<u32> = live_entries[start..i]
                .iter()
                .map(|&(ck, _)| ck as u32)
                .collect();
            if !pages.is_empty() {
                sections.push(HotFilePages {
                    fid,
                    dict_id: file.dict.id,
                    data_len: file.data_len(),
                    storage: file.storage,
                    pages,
                });
            }
        }
        let total_pages = clamp_hot_page_sections(&mut sections);
        let fp = hot_pages_fingerprint(&sections);
        (sections, total_pages, live_weight, fp)
    }

    fn existing_live_snapshot_stats(&self, path: &Path) -> Option<(usize, u64)> {
        let bytes = read_snapshot_bounded(path).ok()?;
        let sections = decode_hot_pages(&bytes).ok()?;
        let disk_fp = hot_pages_fingerprint(&sections);
        let v = self.view.load();
        let live: HashMap<u32, &Arc<PageFile>> = v
            .base
            .iter()
            .flatten()
            .map(|b| (b.file.fid, &b.file))
            .chain(v.segs.iter().flatten().map(|s| (s.file.fid, &s.file)))
            .collect();
        let mut live_pages = 0usize;
        for sec in &sections {
            let Some(file) = live.get(&sec.fid) else {
                continue;
            };
            if file.storage != sec.storage
                || file.dict.id != sec.dict_id
                || file.data_len() != sec.data_len
            {
                continue;
            }
            let file_pages = file.index.pages();
            live_pages += sec
                .pages
                .iter()
                .filter(|&&p| (p as usize) < file_pages)
                .count();
        }
        Some((live_pages, disk_fp))
    }

    pub(crate) fn save_page_cache_snapshot(&self, reason: &str) {
        M.page_cache_usage_bytes.set(self.cache.weight() as f64);
        let Some(path) = self.opts.page_cache_snapshot_path.as_deref() else {
            return;
        };
        let _io_guard = self.snapshot_io_lock.lock().unwrap();
        let started = Instant::now();
        let (sections, total_pages, live_weight, fp) = self.collect_live_hot_pages();
        if total_pages == 0 {
            return;
        }
        if let Some((existing_live_pages, existing_fp)) = self.existing_live_snapshot_stats(path) {
            if existing_fp == fp {
                return;
            }
            let online_reads = self.lookup_reads.load(Ordering::Relaxed);
            if (online_reads == 0 || reason == "warmup") && existing_live_pages >= total_pages {
                return;
            }
            if existing_live_pages > 0
                && total_pages.saturating_mul(2) < existing_live_pages
                && live_weight < self.cache_capacity_bytes / 20
            {
                info!(
                    target: "archive_v4",
                    "preserving existing page-cache snapshot ({existing_live_pages} live pages): current cache holds {total_pages} live pages ({:.1} MiB / {:.2} GiB capacity, {online_reads} online reads)",
                    live_weight as f64 / (1u64 << 20) as f64,
                    self.cache_capacity_bytes as f64 / (1u64 << 30) as f64
                );
                return;
            }
        }
        let buf = encode_hot_pages(&sections, total_pages);
        let tmp_path = snapshot_tmp_path(path);
        let write_res = (|| -> std::io::Result<()> {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            let mut f = std::fs::File::create(&tmp_path)?;
            use std::io::Write;
            f.write_all(&buf)?;
            f.sync_data()?;
            drop(f);
            std::fs::rename(&tmp_path, path)
        })();
        match write_res {
            Ok(()) => {
                M.page_cache_snapshots.increment(1);
                info!(
                    target: "archive_v4",
                    "saved page-cache snapshot ({reason}) to {path:?}: {total_pages} pages across {} files ({:.1} KiB) in {:.1}ms",
                    sections.len(),
                    buf.len() as f64 / 1024.0,
                    started.elapsed().as_secs_f64() * 1e3
                );
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                warn!(
                    target: "archive_v4",
                    "failed to save page-cache snapshot ({reason}) to {path:?}: {e}"
                );
            }
        }
    }

    fn warmup_page_cache(&self) -> PageCacheRestoreReport {
        let mut report = PageCacheRestoreReport::default();
        let Some(path) = self.opts.page_cache_snapshot_path.as_deref() else {
            return report;
        };
        let _io_guard = self.snapshot_io_lock.lock().unwrap();
        let _ = std::fs::remove_file(snapshot_tmp_path(path));
        let bytes = match read_snapshot_bounded(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return report,
            Err(e) => {
                warn!(
                    target: "archive_v4",
                    "could not read page-cache snapshot {path:?}, starting cold: {e}"
                );
                return report;
            }
        };
        report.snapshot_present = true;
        let started = Instant::now();
        let sections = match decode_hot_pages(&bytes) {
            Ok(sections) => sections,
            Err(reason) => {
                warn!(
                    target: "archive_v4",
                    "ignoring invalid page-cache snapshot {path:?} ({reason}), starting cold"
                );
                return report;
            }
        };
        if sections.is_empty() {
            return report;
        }
        let declared_total: usize = sections.iter().map(|s| s.pages.len()).sum();
        report.declared_pages = declared_total;

        let v = self.view.load();
        let live: HashMap<u32, Arc<PageFile>> = v
            .base
            .iter()
            .flatten()
            .map(|b| (b.file.fid, b.file.clone()))
            .chain(
                v.segs
                    .iter()
                    .flatten()
                    .map(|s| (s.file.fid, s.file.clone())),
            )
            .collect();
        drop(v);

        let mut matched: Vec<(Arc<PageFile>, Vec<u32>)> = Vec::with_capacity(sections.len());
        let mut valid_total = 0usize;
        let mut stale_pages = 0usize;
        for sec in sections {
            let Some(file) = live.get(&sec.fid) else {
                stale_pages += sec.pages.len();
                continue;
            };
            if file.storage != sec.storage
                || file.dict.id != sec.dict_id
                || file.data_len() != sec.data_len
            {
                stale_pages += sec.pages.len();
                continue;
            }
            let file_pages = file.index.pages();
            let mut valid = Vec::with_capacity(sec.pages.len());
            for p in sec.pages {
                if (p as usize) < file_pages {
                    valid.push(p);
                } else {
                    stale_pages += 1;
                }
            }
            if !valid.is_empty() {
                valid_total += valid.len();
                matched.push((file.clone(), valid));
            }
        }
        report.valid_pages = valid_total;
        report.stale_pages = stale_pages;
        if valid_total == 0 {
            info!(
                target: "archive_v4",
                "page-cache snapshot {path:?} had no live pages ({stale_pages} stale), starting cold"
            );
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return report;
        }

        // Downsample uniformly across all files when `--db-cache` is smaller
        // than the cache that wrote the snapshot, avoiding self-eviction churn.
        let est_len = (codec::page_target() as u64 + 16).max(64);
        let est_step = (est_len - 1).next_power_of_two() / 8;
        let est_weight = est_len.next_multiple_of(est_step) + 96;
        let max_pages = (self.cache_capacity_bytes / est_weight.max(1))
            .clamp(1, HOT_PAGES_MAX_ENTRIES) as usize;
        let downsampled = downsample_page_lists(&mut matched, valid_total, max_pages, |(_, p)| p);
        report.downsampled_pages = downsampled;

        let mut spans: Vec<WarmupSpan> = Vec::new();
        for (file, pages) in matched {
            let mut s = 0usize;
            while s < pages.len() {
                let (first_off, mut prev_end) = file.index.range(pages[s] as usize);
                if prev_end < first_off {
                    s += 1;
                    continue;
                }
                let mut e = s + 1;
                while e < pages.len() && e - s < WARMUP_COALESCE_MAX_PAGES {
                    let (off, end) = file.index.range(pages[e] as usize);
                    if off < prev_end
                        || end < off
                        || off - prev_end > WARMUP_COALESCE_GAP_BYTES
                        || end - first_off > WARMUP_COALESCE_MAX_BYTES
                    {
                        break;
                    }
                    prev_end = end;
                    e += 1;
                }
                spans.push(WarmupSpan {
                    file: file.clone(),
                    first_off,
                    last_end: prev_end,
                    pages: pages[s..e].to_vec(),
                });
                s = e;
            }
        }
        if spans.is_empty() {
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return report;
        }

        let workers = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(1, 8)
            .min(spans.len());
        for span in spans.iter().take(workers * 2) {
            span.file
                .advise_willneed_range(span.first_off, span.last_end);
        }
        let next_idx = AtomicUsize::new(0);
        let warmed_pages = AtomicU64::new(0);
        let warmed_bytes = AtomicU64::new(0);
        let failed_spans = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= spans.len() {
                        break;
                    }
                    if let Some(ahead) = spans.get(idx + workers * 2) {
                        ahead
                            .file
                            .advise_willneed_range(ahead.first_off, ahead.last_end);
                    }
                    let span = &spans[idx];
                    match span.file.read_pages_coalesced(&span.pages) {
                        Ok((decoded, bytes_read)) => {
                            let fid_prefix = (span.file.fid as u64) << 32;
                            let count = decoded.len() as u64;
                            for (page_idx, page) in decoded {
                                self.cache.insert(fid_prefix | page_idx as u64, page);
                            }
                            warmed_pages.fetch_add(count, Ordering::Relaxed);
                            warmed_bytes.fetch_add(bytes_read, Ordering::Relaxed);
                        }
                        Err(e) => {
                            if failed_spans.fetch_add(1, Ordering::Relaxed) == 0 {
                                warn!(
                                    target: "archive_v4",
                                    "page-cache warmup skipped unreadable span in {:?}: {e}",
                                    span.file.base
                                );
                            }
                        }
                    }
                });
            }
        });

        let warmed = warmed_pages.load(Ordering::Relaxed);
        let stored = warmed_bytes.load(Ordering::Relaxed);
        let failed = failed_spans.load(Ordering::Relaxed);
        let cached_now = self.cache.len();
        let weight = self.cache.weight();
        M.page_cache_usage_bytes.set(weight as f64);
        M.page_cache_warmed_pages.increment(warmed);
        M.page_cache_warmed_bytes.increment(stored);
        let elapsed = started.elapsed();
        info!(
            target: "archive_v4",
            "warmed page cache from {path:?}: {warmed}/{declared_total} pages ({cached_now} resident, {stale_pages} stale, {downsampled} downsampled, {:.1} MiB stored in {} coalesced reads, {:.1} MiB cache weight) in {:.1}ms",
            stored as f64 / (1u64 << 20) as f64,
            spans.len(),
            weight as f64 / (1u64 << 20) as f64,
            elapsed.as_secs_f64() * 1e3
        );
        report.warmed_pages = warmed;
        report.failed_spans = failed;
        report.stored_bytes = stored;
        report.cache_weight_bytes = weight;
        report.elapsed_ms = elapsed.as_millis() as u64;
        report
    }
}

/// Codes a serving node holds the table of in memory that are worth a
/// warning, and another for each as many more: 305 MiB.
const CODES_HELD_WARN: u64 = 20_000_000;

/// Whether to warn that the table of `count` codes, `before` until now, is
/// in memory and not to be saved.
fn codes_held_warning(opts: &Options, before: u64, count: u64) -> bool {
    opts.background
        && opts.code_map_min_codes == 0
        && count / CODES_HELD_WARN > before / CODES_HELD_WARN
}

fn warn_codes_held(opts: &Options, before: u64, count: u64) {
    if codes_held_warning(opts, before, count) {
        warn!(
            target: "archive_v4",
            "the table of {count} codes takes {:.0} MiB of memory: set --archive-v4-code-map-min-codes or {} to have it in a file",
            (count * 16) as f64 / (1u64 << 20) as f64,
            side::SAVE_FROM_VAR,
        );
    }
}

/// Memory the index of every file in `v` takes.
fn index_bytes(v: &View) -> u64 {
    v.base
        .iter()
        .flatten()
        .map(|b| b.file.index.mem_bytes())
        .chain(v.segs.iter().flatten().map(|s| s.file.index.mem_bytes()))
        .sum()
}

const HOT_PAGES_MAGIC: &[u8; 8] = b"LFV4HP01";
const HOT_PAGES_VERSION: u32 = 1;
const HOT_PAGES_HEADER_BYTES: usize = 32;
const HOT_PAGES_FILE_HEADER_BYTES: usize = 24;
const HOT_PAGES_CRC_BYTES: usize = 4;
const HOT_PAGES_MAX_ENTRIES: u64 = 16_000_000;
const HOT_PAGES_MAX_SECTIONS: usize = 65_536;
const HOT_PAGES_MAX_FILE_BYTES: u64 = HOT_PAGES_HEADER_BYTES as u64
    + (HOT_PAGES_MAX_SECTIONS as u64) * (HOT_PAGES_FILE_HEADER_BYTES as u64)
    + HOT_PAGES_MAX_ENTRIES * 4
    + HOT_PAGES_CRC_BYTES as u64;
const WARMUP_COALESCE_GAP_BYTES: u64 = 16 << 10;
const WARMUP_COALESCE_MAX_BYTES: u64 = 512 << 10;
const WARMUP_COALESCE_MAX_PAGES: usize = 64;
const HOT_PAGES_SNAPSHOT_INTERVAL: Duration = Duration::from_secs(600);

struct HotFilePages {
    fid: u32,
    dict_id: u32,
    data_len: u64,
    storage: bool,
    pages: Vec<u32>,
}

struct WarmupSpan {
    file: Arc<PageFile>,
    first_off: u64,
    last_end: u64,
    pages: Vec<u32>,
}

fn snapshot_tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

fn read_snapshot_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len > HOT_PAGES_MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("snapshot size {len} exceeds limit {HOT_PAGES_MAX_FILE_BYTES}"),
        ));
    }
    let mut buf = Vec::with_capacity(len as usize);
    f.take(HOT_PAGES_MAX_FILE_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > HOT_PAGES_MAX_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "snapshot grew past size limit during read",
        ));
    }
    Ok(buf)
}

fn downsample_page_lists<T>(
    items: &mut Vec<T>,
    valid_total: usize,
    max_pages: usize,
    mut pages_mut: impl FnMut(&mut T) -> &mut Vec<u32>,
) -> usize {
    if valid_total <= max_pages {
        return 0;
    }
    let mut dropped = 0usize;
    let mut seen = 0u128;
    let max_u128 = max_pages.max(1) as u128;
    let total_u128 = valid_total as u128;
    for item in items.iter_mut() {
        pages_mut(item).retain(|_| {
            let i = seen;
            seen += 1;
            let keep = (i * max_u128) / total_u128 != ((i + 1) * max_u128) / total_u128;
            if !keep {
                dropped += 1;
            }
            keep
        });
    }
    items.retain_mut(|item| !pages_mut(item).is_empty());
    dropped
}

fn clamp_hot_page_sections(sections: &mut Vec<HotFilePages>) -> usize {
    sections.retain(|s| !s.pages.is_empty());
    if sections.len() > HOT_PAGES_MAX_SECTIONS {
        sections.sort_unstable_by(|a, b| {
            b.pages
                .len()
                .cmp(&a.pages.len())
                .then_with(|| a.fid.cmp(&b.fid))
        });
        sections.truncate(HOT_PAGES_MAX_SECTIONS);
        sections.sort_unstable_by_key(|s| s.fid);
    }
    let total: usize = sections.iter().map(|s| s.pages.len()).sum();
    let max_entries = usize::try_from(HOT_PAGES_MAX_ENTRIES).unwrap_or(usize::MAX);
    if total > max_entries {
        downsample_page_lists(sections, total, max_entries, |s| &mut s.pages);
        sections.iter().map(|s| s.pages.len()).sum()
    } else {
        total
    }
}

fn hot_pages_fingerprint(sections: &[HotFilePages]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(&(sections.len() as u64).to_le_bytes());
    for sec in sections {
        mix(&sec.fid.to_le_bytes());
        mix(&sec.dict_id.to_le_bytes());
        mix(&sec.data_len.to_le_bytes());
        mix(&[sec.storage as u8]);
        mix(&(sec.pages.len() as u64).to_le_bytes());
        for &p in &sec.pages {
            mix(&p.to_le_bytes());
        }
    }
    h
}

fn encode_hot_pages(sections: &[HotFilePages], total_pages: usize) -> Vec<u8> {
    let cap = HOT_PAGES_HEADER_BYTES
        .saturating_add(sections.len().saturating_mul(HOT_PAGES_FILE_HEADER_BYTES))
        .saturating_add(total_pages.saturating_mul(4))
        .saturating_add(HOT_PAGES_CRC_BYTES);
    let mut buf = Vec::with_capacity(cap);
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    buf.extend_from_slice(HOT_PAGES_MAGIC);
    buf.extend_from_slice(&HOT_PAGES_VERSION.to_le_bytes());
    buf.extend_from_slice(&(sections.len() as u32).to_le_bytes());
    buf.extend_from_slice(&(total_pages as u64).to_le_bytes());
    buf.extend_from_slice(&now_secs.to_le_bytes());
    for sec in sections {
        debug_assert!(!sec.pages.is_empty());
        buf.extend_from_slice(&sec.fid.to_le_bytes());
        buf.extend_from_slice(&sec.dict_id.to_le_bytes());
        buf.extend_from_slice(&sec.data_len.to_le_bytes());
        buf.extend_from_slice(&(sec.storage as u32).to_le_bytes());
        buf.extend_from_slice(&(sec.pages.len() as u32).to_le_bytes());
        for &p in &sec.pages {
            buf.extend_from_slice(&p.to_le_bytes());
        }
    }
    let crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    buf
}

fn decode_hot_pages(bytes: &[u8]) -> Result<Vec<HotFilePages>, &'static str> {
    if bytes.len() < HOT_PAGES_HEADER_BYTES + HOT_PAGES_CRC_BYTES {
        return Err("file shorter than header");
    }
    if bytes.len() as u64 > HOT_PAGES_MAX_FILE_BYTES {
        return Err("file size exceeds sanity limit");
    }
    if &bytes[0..8] != HOT_PAGES_MAGIC {
        return Err("bad magic");
    }
    if u32::from_le_bytes(bytes[8..12].try_into().unwrap()) != HOT_PAGES_VERSION {
        return Err("unsupported version");
    }
    let body_end = bytes.len() - HOT_PAGES_CRC_BYTES;
    let expected_crc = u32::from_le_bytes(bytes[body_end..].try_into().unwrap());
    if crc32fast::hash(&bytes[..body_end]) != expected_crc {
        return Err("crc32 mismatch");
    }
    let file_count = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let declared_pages = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    if declared_pages == 0 || file_count == 0 {
        return Err("empty snapshot");
    }
    if declared_pages > HOT_PAGES_MAX_ENTRIES {
        return Err("entry count exceeds sanity limit");
    }
    if file_count > HOT_PAGES_MAX_SECTIONS || (file_count as u64) > declared_pages {
        return Err("file count exceeds sanity limit");
    }
    let mut pos = HOT_PAGES_HEADER_BYTES;
    let mut sections = Vec::with_capacity(file_count.min(4096));
    let mut seen_pages = 0u64;
    let mut prev_fid: Option<u32> = None;
    for _ in 0..file_count {
        let hdr_end = pos
            .checked_add(HOT_PAGES_FILE_HEADER_BYTES)
            .ok_or("file header offset overflow")?;
        if hdr_end > body_end {
            return Err("truncated file header");
        }
        let fid = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
        if prev_fid.is_some_and(|pf| fid <= pf) {
            return Err("non-ascending fid sections");
        }
        prev_fid = Some(fid);
        let dict_id = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap());
        let data_len = u64::from_le_bytes(bytes[pos + 8..pos + 16].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[pos + 16..pos + 20].try_into().unwrap());
        if flags > 1 {
            return Err("invalid file flags");
        }
        let page_count = u32::from_le_bytes(bytes[pos + 20..pos + 24].try_into().unwrap()) as usize;
        if page_count == 0 {
            return Err("empty file section");
        }
        pos = hdr_end;
        let pages_bytes = page_count
            .checked_mul(4)
            .ok_or("page list byte length overflow")?;
        let end = pos
            .checked_add(pages_bytes)
            .ok_or("page list end overflow")?;
        if end > body_end {
            return Err("truncated page list");
        }
        seen_pages = seen_pages
            .checked_add(page_count as u64)
            .ok_or("total page count overflow")?;
        if seen_pages > declared_pages {
            return Err("page count exceeds header total");
        }
        let mut pages = Vec::with_capacity(page_count);
        let mut prev_page: Option<u32> = None;
        for chunk in bytes[pos..end].chunks_exact(4) {
            let p = u32::from_le_bytes(chunk.try_into().unwrap());
            if prev_page.is_some_and(|pp| p <= pp) {
                return Err("non-ascending page indices");
            }
            prev_page = Some(p);
            pages.push(p);
        }
        pos = end;
        sections.push(HotFilePages {
            fid,
            dict_id,
            data_len,
            storage: flags == 1,
            pages,
        });
    }
    if pos != body_end || seen_pages != declared_pages {
        return Err("trailing bytes or mismatched page count");
    }
    Ok(sections)
}

/// A range of a latest-state scan: a base file (none while the kind has no
/// base) and the bounds of its keys.
type LatestRange = (Option<Arc<PageFile>>, Option<[u8; 64]>, Option<[u8; 64]>);

/// The newest version of every key of one kind in the store's files, in
/// key order: see [`Store::latest`]. Base files hold disjoint key ranges;
/// each is merged with the part of the delta segments in its range, so a
/// scan reads one base file and the segments at a time.
pub(crate) struct Latest {
    ranges: std::vec::IntoIter<LatestRange>,
    segs: Vec<Arc<PageFile>>,
    merge: Option<MergeIter>,
    /// The newest version of the current key so far.
    held: Option<Rec>,
    k: usize,
}

impl Latest {
    /// The next key's newest version, deletions and zero slots included.
    pub(crate) fn next(&mut self) -> Result<Option<Rec>, Error> {
        loop {
            let r = match self.merge.as_mut() {
                Some(merge) => merge.next()?,
                None => None,
            };
            let Some(r) = r else {
                match self.ranges.next() {
                    Some((base, lo, hi)) => {
                        // The base file first: a segment that repeats one
                        // of its versions repeats it as it is.
                        let inputs = base
                            .map(|b| Cursor::new(b, None, None, 0, u64::MAX))
                            .into_iter()
                            .chain(
                                self.segs
                                    .iter()
                                    .map(|s| Cursor::new(s.clone(), lo, hi, 0, u64::MAX)),
                            )
                            .collect();
                        self.merge = Some(MergeIter::new(inputs)?);
                        continue;
                    }
                    None => {
                        self.merge = None;
                        return Ok(self.held.take());
                    }
                }
            };
            // Versions of a key come in block order: the last one is the newest.
            match &self.held {
                Some(h) if h.key[..self.k] == r.key[..self.k] => self.held = Some(r),
                _ => {
                    if let Some(prev) = self.held.replace(r) {
                        return Ok(Some(prev));
                    }
                }
            }
        }
    }
}

impl Store {
    /// Whether `dir` holds a store.
    pub(crate) fn exists(dir: &Path) -> bool {
        dir.join(MANIFEST).is_file()
    }

    /// Lay out an empty store at `dir`.
    pub(crate) fn create(dir: &Path) -> Result<(), Error> {
        std::fs::create_dir_all(dir)?;
        if Self::exists(dir) {
            return Ok(());
        }
        side::create(dir)?;
        ManifestData::empty().write(dir)
    }

    /// Lay out a store at `dir` over base files, and block and code files,
    /// already written there (an offline conversion). The base files of a
    /// kind must cover disjoint, ascending key ranges.
    pub(crate) fn create_with_base(
        dir: &Path,
        files: Vec<NewBase>,
        blocks: BlocksMeta,
        codes: CodesMeta,
    ) -> Result<(), Error> {
        let mut m = ManifestData::empty();
        m.blocks = blocks;
        m.codes = codes;
        let mut dict_ids: HashMap<String, u32> = HashMap::new();
        for f in files {
            let dict = match &f.dict {
                None => NO_DICT,
                Some(name) => match dict_ids.get(name) {
                    Some(id) => *id,
                    None => {
                        let id = m.next_dict;
                        m.next_dict += 1;
                        // Under the store's own name for it.
                        std::fs::rename(dir.join(name), dir.join(dict_file(id)))?;
                        m.dicts.push((id, dict_file(id)));
                        dict_ids.insert(name.clone(), id);
                        id
                    }
                },
            };
            let kind = f.storage as usize;
            // New segments use the dictionary of the kind's first base file.
            if m.segdict[kind] == NO_DICT {
                m.segdict[kind] = dict;
            }
            m.base
                .push((kind, f.fid, dict, f.hi, f.records, f.name, f.first_key));
            m.next_fid = m.next_fid.max(f.fid + 1);
        }
        sync_dir(dir)?;
        m.write(dir)
    }

    pub(crate) fn open(dir: &Path, opts: Options) -> Result<Self, Error> {
        let started = Instant::now();
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(LOCK))?;
        {
            use std::os::fd::AsRawFd;
            // SAFETY: `flock` on a descriptor this function owns.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(Error::UnSupported(format!(
                    "the archive v4 store {} is open in another process",
                    dir.display()
                )));
            }
        }
        let m = ManifestData::parse(&std::fs::read_to_string(dir.join(MANIFEST))?)?;
        if let Some(block) = m.rewinding {
            // Some files hold the history up to that block, others beyond.
            if opts.background {
                return Err(Error::UnSupported(format!(
                    "a rewind of this archive to block {block} was cut short: run it again \
                     (to that block or below) before the archive is used"
                )));
            }
            warn!(target: "archive_v4", "a rewind to block {block} was cut short and is to be run again");
        }
        let mut dicts: HashMap<u32, Arc<Dict>> = HashMap::new();
        dicts.insert(NO_DICT, Arc::new(Dict::new(NO_DICT, Vec::new())));
        for (id, name) in &m.dicts {
            dicts.insert(
                *id,
                Arc::new(Dict::new(*id, std::fs::read(dir.join(name))?)),
            );
        }
        let dict = |id: u32| -> Result<Arc<Dict>, Error> {
            dicts
                .get(&id)
                .cloned()
                .ok_or_else(|| corrupt(format!("manifest names unknown dictionary {id}")))
        };
        // Leftovers of an interrupted flush, merge or rewrite.
        let mut known: HashSet<String> = [MANIFEST.to_string()].into();
        known.extend(m.dicts.iter().map(|d| d.1.clone()));
        for name in m
            .base
            .iter()
            .map(|b| &b.5)
            .chain(m.segs.iter().map(|s| &s.8))
        {
            known.extend(["v4", "cidx", "bloom"].map(|ext| format!("{name}.{ext}")));
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = ["seg-", "base-", "flt-", "dict-"]
                .iter()
                .any(|p| name.starts_with(p))
                || name.ends_with(".tmp");
            if ours && !known.contains(&name) {
                warn!(target: "archive_v4", "removing leftover file {name}");
                let _ = std::fs::remove_file(entry.path());
            }
        }

        // Indexes are read in parallel: a large archive has gigabytes.
        type Job<'a> = Box<dyn FnOnce() -> Result<(), Error> + Send + 'a>;
        let base_slots: Vec<Mutex<Option<BaseFile>>> =
            m.base.iter().map(|_| Mutex::new(None)).collect();
        let seg_slots: Vec<Mutex<Option<Seg>>> = m.segs.iter().map(|_| Mutex::new(None)).collect();
        let mut jobs: Vec<Job> = Vec::new();
        for (i, (kind, fid, d, hi, records, name, first_key)) in m.base.iter().enumerate() {
            let (slot, d) = (&base_slots[i], dict(*d)?);
            jobs.push(Box::new(move || {
                let file = PageFile::open(&dir.join(name), *fid, *kind == 1, d)?;
                *slot.lock().unwrap() = Some(BaseFile {
                    file: Arc::new(file),
                    name: name.clone(),
                    hi: *hi,
                    records: *records,
                    first_key: *first_key,
                });
                Ok(())
            }));
        }
        for (i, (kind, fid, d, lo, hi, level, records, distinct, name)) in m.segs.iter().enumerate()
        {
            let (slot, d) = (&seg_slots[i], dict(*d)?);
            jobs.push(Box::new(move || {
                let base = dir.join(name);
                let file = PageFile::open(&base, *fid, *kind == 1, d)?;
                *slot.lock().unwrap() = Some(Seg {
                    file: Arc::new(file),
                    name: name.clone(),
                    lo: *lo,
                    hi: *hi,
                    level: *level,
                    records: *records,
                    distinct: *distinct,
                    bloom: Bloom::load(&bloom_path(&base))?,
                });
                Ok(())
            }));
        }
        let jobs = Mutex::new(jobs);
        let errors: Mutex<Vec<Error>> = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| loop {
                    let Some(job) = jobs.lock().unwrap().pop() else {
                        break;
                    };
                    if let Err(e) = job() {
                        errors.lock().unwrap().push(e);
                    }
                });
            }
        });
        drop(jobs);
        if let Some(e) = errors.into_inner().unwrap().pop() {
            return Err(e);
        }
        let mut view = View {
            active: Arc::new(Mem::default()),
            frozen: None,
            segs: [Vec::new(), Vec::new()],
            base: [Vec::new(), Vec::new()],
            blocks: m.blocks,
            codes: m.codes,
        };
        let blocks = Blocks::open(dir, m.blocks, opts.block_cache_bytes)?;
        let codes = Codes::open(dir, m.codes, opts.code_map_min_codes)?;
        for (slot, entry) in base_slots.into_iter().zip(&m.base) {
            let b = slot.into_inner().unwrap().expect("opened");
            view.base[entry.0].push(Arc::new(b));
        }
        for (slot, entry) in seg_slots.into_iter().zip(&m.segs) {
            let s = slot.into_inner().unwrap().expect("opened");
            view.segs[entry.0].push(Arc::new(s));
        }
        for kind in 0..2 {
            let k = key_len(kind == 1);
            view.base[kind].sort_by(|a, b| a.first_key.cmp(&b.first_key));
            if view.base[kind]
                .windows(2)
                .any(|w| w[0].first_key[..k] >= w[1].first_key[..k])
            {
                return Err(corrupt("base files overlap"));
            }
            view.segs[kind].sort_by_key(|s| s.lo);
            if view.segs[kind].windows(2).any(|w| w[0].hi >= w[1].lo) {
                return Err(corrupt("segments overlap"));
            }
        }
        // What the index and filters hold now, and room for what the delta
        // may grow to, come out of the budget; the page cache gets the rest.
        let index = index_bytes(&view);
        let seg_filters: u64 = view
            .segs
            .iter()
            .flatten()
            .map(|s| s.bloom.mem_bytes())
            .sum();
        let side = blocks.mem_bytes() + codes.mem_bytes() + opts.block_cache_bytes;
        let reserved = index
            + side
            + seg_filters.max(if opts.delta_filter_bytes == u64::MAX {
                0
            } else {
                opts.delta_filter_bytes
            });
        let residual = opts.budget_bytes.saturating_sub(reserved).max(64 << 20);
        let cache_bytes = if opts.max_page_cache_bytes == 0 {
            residual
        } else {
            residual.min(opts.max_page_cache_bytes).max(64 << 20)
        };
        let next_block = view.durable().map_or(0, |d| d + 1);
        warn_codes_held(&opts, 0, view.codes.count);
        let host = host_name();
        let rewrite_factor = rewrite_factor(opts.rewrite_jitter, &host);
        if opts.background {
            info!(
                target: "archive_v4",
                "background IO: {:.0} MB/s, paused while lookups read {:.0} pages/s or more until {:.0}s below (0: never), nice {}; base rewrite at {rewrite_factor:.3} times the configured delta, or its filters at 1/{rewrite_factor:.3} of their limit (host {host:?})",
                opts.rewrite_bytes_per_sec / 1e6,
                opts.pause_reads_per_sec,
                opts.resume_after.as_secs_f64(),
                opts.background_nice,
            );
        }
        M.rewrite_threshold_factor.set(rewrite_factor);
        info!(
            target: "archive_v4",
            "opened {dir:?} in {:.1}s: {} base files, {} segments, {} blocks and {} codes, through block {:?}; index {:.2} GiB, segment filters {:.1} MiB, page cache {:.2} GiB",
            started.elapsed().as_secs_f64(),
            view.base.iter().flatten().count(),
            view.segs.iter().flatten().count(),
            view.blocks.count,
            view.codes.count,
            view.durable(),
            index as f64 / (1u64 << 30) as f64,
            seg_filters as f64 / (1u64 << 20) as f64,
            cache_bytes as f64 / (1u64 << 30) as f64,
        );
        let inner = Arc::new(Inner {
            dir: dir.to_path_buf(),
            cache: QuickCache::with_weighter(
                (cache_bytes / (codec::page_target() as u64 + 1024)) as usize,
                cache_bytes,
                PageWeighter,
            ),
            cache_capacity_bytes: cache_bytes,
            view: ArcSwap::from_pointee(view),
            write: Mutex::new(()),
            state: Mutex::new(State {
                next_fid: m.next_fid,
                next_dict: m.next_dict,
                dicts,
                segdict: m.segdict,
                pass: m.pass,
                rewinding: m.rewinding,
            }),
            next_block: AtomicU64::new(next_block),
            flush_lock: Mutex::new(()),
            flush_cv: Condvar::new(),
            rewriting: Mutex::new(()),
            merging: Mutex::new(()),
            rewrite_lock: Mutex::new(false),
            merge_lock: Mutex::new(false),
            merge_cv: Condvar::new(),
            code_lock: Mutex::new(false),
            code_cv: Condvar::new(),
            snapshot_io_lock: Mutex::new(()),
            snapshot_wake_lock: Mutex::new(false),
            snapshot_wake_cv: Condvar::new(),
            paced: Mutex::new(Instant::now()),
            lookup_reads: AtomicU64::new(0),
            gate: Mutex::new(LoadGate::new(
                opts.pause_reads_per_sec,
                opts.resume_after,
                Instant::now(),
                0,
            )),
            gate_waiters: AtomicUsize::new(0),
            rewrite_factor,
            rewrite_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            failed: Mutex::new(None),
            blocks,
            codes,
            _lock: lock,
            opts,
        });
        inner.set_gauges(&inner.view.load());
        M.page_cache_capacity_bytes.set(cache_bytes as f64);
        let restore_report = inner.warmup_page_cache();
        let mut threads = Vec::new();
        if inner.opts.background {
            let mut tasks: Vec<(&str, fn(&Inner))> = vec![
                ("v4-flush", Inner::flusher),
                ("v4-merge", Inner::merger),
                ("v4-rewrite", Inner::rewriter),
            ];
            if inner.opts.page_cache_snapshot_path.is_some() {
                tasks.push(("v4-hotpages", Inner::snapshotter));
            }
            if inner.opts.code_map_min_codes > 0 {
                tasks.push(("v4-codes", Inner::code_saver));
            }
            for (name, run) in tasks {
                let inner = inner.clone();
                // Flushes keep the priority of the writes: a memtable must
                // get out.
                let nice = if name == "v4-flush" {
                    0
                } else {
                    inner.opts.background_nice
                };
                threads.push(
                    std::thread::Builder::new()
                        .name(name.into())
                        .spawn(move || {
                            lower_priority(nice);
                            run(&inner)
                        })?,
                );
            }
        }
        Ok(Self {
            inner,
            threads: Mutex::new(threads),
            restore_report,
        })
    }

    /// The last block held by a file: blocks above it live in the memtable
    /// only and must be applied again after a restart.
    #[cfg(test)]
    pub(crate) fn durable(&self) -> Option<u64> {
        self.inner.view.load().durable()
    }

    /// The last block applied.
    pub(crate) fn head(&self) -> Option<u64> {
        self.inner.next_block.load(Ordering::Acquire).checked_sub(1)
    }

    /// The greatest version of `key` at or below `h`. An account key is the
    /// 32-byte address hash; a storage key is address hash ‖ slot hash.
    pub(crate) fn get(&self, storage: bool, key: &[u8], h: u64) -> Result<Read, Error> {
        debug_assert_eq!(key.len(), key_len(storage));
        self.inner.get(storage, key, h)
    }

    /// Batched [`Self::get`]: one result per input, same order, sharing one
    /// store [`View`], grouping same-page lookups into a single page decode,
    /// and prefetching/decompressing uncached pages concurrently.
    pub(crate) fn get_many(
        &self,
        storage: bool,
        keys: &[&[u8]],
        h: u64,
    ) -> Result<Vec<Read>, Error> {
        for key in keys {
            debug_assert_eq!(key.len(), key_len(storage));
        }
        self.inner.get_many(storage, keys, h)
    }

    /// Add the versions of `block`: at most one per key. See
    /// [`Self::commit`].
    #[cfg(test)]
    pub(crate) fn apply(
        &self,
        block: u64,
        accounts: &[([u8; 32], Val)],
        slots: &[([u8; 64], [u8; 32])],
    ) -> Result<(), Error> {
        self.commit(&[(block, accounts, slots)], &[], &[])
    }

    /// Add blocks: their versions (at most one per key and block), their
    /// infos, and code first seen in them; `versions` and `blocks` in block
    /// order. Blocks come in order. The block applied last may be applied
    /// again, as the block it is: with the hash it has, and its versions
    /// are written over (a different block at that number needs a rewind);
    /// a block on its way into the files is only accepted again with the
    /// hash they have, and without versions. A block without versions only
    /// moves the head. Everything stays in memory until
    /// [`Self::flush_if_due`] or [`Self::flush`] writes it out.
    ///
    /// Readers do not wait for the writer. They take a block for applied
    /// when they find its info or see the head at it, so those come last:
    /// first the code (found by its hash), then per block its versions,
    /// its info, the head.
    pub(crate) fn commit(
        &self,
        versions: &[BlockVersions],
        blocks: &[(u64, BlockRec)],
        codes: &[([u8; 32], Arc<[u8]>)],
    ) -> Result<(), Error> {
        let inner = &*self.inner;
        inner.check_failed()?;
        let top = versions
            .iter()
            .map(|v| v.0)
            .chain(blocks.iter().map(|b| b.0))
            .max();
        if let Some(block) = top.filter(|b| *b > u32::MAX as u64) {
            return Err(Error::UnSupported(format!(
                "archive schema v4 holds block numbers up to 2^32, not {block}"
            )));
        }
        let _w = inner.write.lock().unwrap();
        let v = inner.view.load_full();
        // Blocks up to here are in the files, or in the memtable being
        // written to them.
        let fixed = v
            .frozen
            .as_ref()
            .and_then(|m| m.span())
            .map(|span| span.1)
            .max(v.durable());
        let is_fixed = |block: u64| fixed.is_some_and(|f| block <= f);
        let refuse = |block: u64| {
            Error::UnSupported(format!(
                "archive schema v4 already holds state up to block {}; writing block {block} \
                 needs a rewind to below it first (a head-only rewind is not supported)",
                inner.next_block.load(Ordering::Acquire).saturating_sub(1)
            ))
        };
        let mem = &v.active;
        for (hash, code) in codes {
            mem.put_code(*hash, code.clone());
        }
        let (mut vi, mut bi) = (0, 0);
        loop {
            let block = match (versions.get(vi), blocks.get(bi)) {
                (Some(v), Some(b)) => v.0.min(b.0),
                (Some(v), None) => v.0,
                (None, Some(b)) => b.0,
                (None, None) => break,
            };
            let next = inner.next_block.load(Ordering::Acquire);
            // The info to put, once the block's versions are in.
            let mut info = None;
            if let Some((_, rec)) = blocks.get(bi).filter(|b| b.0 == block) {
                bi += 1;
                if is_fixed(block) {
                    let held = v
                        .frozen
                        .as_ref()
                        .and_then(|m| m.block(block))
                        .map_or_else(|| inner.blocks.get(block), |rec| Ok(Some(rec)))?;
                    if held.map(|held| held.0) != Some(rec.0) {
                        return Err(refuse(block));
                    }
                } else if block + 1 < next || mem.block(block).is_some_and(|held| held.0 != rec.0) {
                    // Below the head, or another block in the head's place:
                    // the versions the first one wrote would stay.
                    return Err(refuse(block));
                } else {
                    info = Some(rec);
                }
            }
            if let Some((_, accounts, slots)) = versions.get(vi).filter(|v| v.0 == block) {
                vi += 1;
                if !accounts.is_empty() || !slots.is_empty() {
                    if block + 1 < next || is_fixed(block) {
                        return Err(refuse(block));
                    }
                    let mut key = [0u8; 64];
                    for (address, val) in accounts.iter() {
                        key[..32].copy_from_slice(address);
                        mem.insert(false, &key, block, val)?;
                    }
                    for (key, value) in slots.iter() {
                        mem.insert(true, key, block, &Val::Storage(*value))?;
                    }
                }
                if !is_fixed(block) && block + 1 >= next {
                    mem.note_block(block);
                }
            }
            if let Some(rec) = info {
                mem.put_block(block, rec.clone());
            }
            inner.next_block.fetch_max(block + 1, Ordering::AcqRel);
        }
        M.memtable_versions.set(mem.versions() as f64);
        Ok(())
    }

    /// The hash and info of block `number`.
    pub(crate) fn block(&self, number: u64) -> Result<Option<BlockRec>, Error> {
        let v = self.inner.view.load();
        match v
            .active
            .block(number)
            .or_else(|| v.frozen.as_ref().and_then(|m| m.block(number)))
        {
            Some(rec) => Ok(Some(rec)),
            None => self.inner.blocks.get(number),
        }
    }

    /// The hash of block `number`.
    pub(crate) fn block_hash(&self, number: u64) -> Result<Option<[u8; 32]>, Error> {
        let v = self.inner.view.load();
        match v
            .active
            .block(number)
            .or_else(|| v.frozen.as_ref().and_then(|m| m.block(number)))
        {
            Some(rec) => Ok(Some(rec.0)),
            None => Ok(self.inner.blocks.get(number)?.map(|rec| rec.0)),
        }
    }

    /// The first 8 bytes of the hash of each block in `[from, to)` that has
    /// one, in order.
    pub(crate) fn scan_block_prefixes(
        &self,
        from: u64,
        to: u64,
        f: &mut dyn FnMut(u64, u64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let v = self.inner.view.load_full();
        // The files first, as the view saw them; then what its memtables
        // hold above them.
        let files_end = v.blocks.last().map_or(0, |last| last + 1);
        self.inner
            .blocks
            .scan_prefixes(from, to.min(files_end), &mut |number, prefix| {
                if prefix != 0 {
                    f(number, prefix)?;
                }
                Ok(())
            })?;
        let mut in_mem: Vec<(u64, BlockRec)> = Vec::new();
        for mem in v.frozen.iter().chain([&v.active]) {
            in_mem.extend(mem.blocks_in(from.max(files_end), to));
        }
        in_mem.sort_by_key(|b| b.0);
        in_mem.dedup_by_key(|b| b.0);
        for (number, rec) in in_mem {
            f(number, u64::from_be_bytes(rec.0[..8].try_into().unwrap()))?;
        }
        Ok(())
    }

    /// The view, if the files hold every block applied: the latest-state
    /// scans read the files only.
    fn files_only(&self) -> Result<Arc<View>, Error> {
        if let Some(block) = self.inner.state.lock().unwrap().rewinding {
            // Some files hold the history up to that block, others beyond.
            return Err(Error::UnSupported(format!(
                "a rewind of this archive to block {block} was cut short: run it again before \
                 a latest-state scan"
            )));
        }
        let v = self.inner.view.load_full();
        if !v.active.is_empty() || v.active.has_code() || v.frozen.is_some() {
            return Err(Error::UnSupported(
                "a latest-state scan of a schema v4 archive reads its files, and some blocks \
                 or code are only in memory: flush them first"
                    .into(),
            ));
        }
        Ok(v)
    }

    /// The newest version of every key of one kind at the head, in key
    /// order (an account key is the address hash, a storage key address
    /// hash ‖ slot hash): what a state database made from the archive
    /// holds, before deleted accounts and zero slots are left out. Every
    /// block must be in the files, as after an open. The scan reads the
    /// files front to back and keeps no lock; files a rewrite replaces
    /// meanwhile stay readable while it has them open.
    pub(crate) fn latest(&self, storage: bool) -> Result<Latest, Error> {
        let v = self.files_only()?;
        let kind = storage as usize;
        let base = &v.base[kind];
        let ranges: Vec<_> = if base.is_empty() {
            vec![(None, None, None)]
        } else {
            base.iter()
                .enumerate()
                .map(|(i, b)| {
                    (
                        Some(b.file.clone()),
                        (i > 0).then_some(b.first_key),
                        base.get(i + 1).map(|next| next.first_key),
                    )
                })
                .collect()
        };
        Ok(Latest {
            ranges: ranges.into_iter(),
            segs: v.segs[kind].iter().map(|s| s.file.clone()).collect(),
            merge: None,
            held: None,
            k: key_len(storage),
        })
    }

    /// Every code once, in hash order. Every block must be in the files, as
    /// for [`Self::latest`].
    pub(crate) fn codes(&self) -> Result<CodeScan, Error> {
        self.files_only()?;
        self.inner.codes.scan()
    }

    /// The code with hash `hash`.
    pub(crate) fn code(&self, hash: &[u8; 32]) -> Result<Option<Vec<u8>>, Error> {
        let v = self.inner.view.load();
        match v
            .active
            .code(hash)
            .or_else(|| v.frozen.as_ref().and_then(|m| m.code(hash)))
        {
            Some(code) => Ok(Some(code.to_vec())),
            None => self.inner.codes.get(hash),
        }
    }

    /// Batched [`Self::code`]: one result per input hash, sharing one store
    /// [`View`] and reading/decompressing `code.dat` records in file-offset
    /// order across the shared worker pool.
    pub(crate) fn code_many(&self, hashes: &[&[u8; 32]]) -> Result<Vec<Option<Vec<u8>>>, Error> {
        match hashes.len() {
            0 => return Ok(Vec::new()),
            1 => return Ok(vec![self.code(hashes[0])?]),
            _ => {}
        }
        let v = self.inner.view.load();
        let mut out: Vec<Option<Vec<u8>>> = vec![None; hashes.len()];
        let mut disk_indices: Vec<usize> = Vec::with_capacity(hashes.len());
        let mut disk_hashes: Vec<&[u8; 32]> = Vec::with_capacity(hashes.len());
        for (i, hash) in hashes.iter().enumerate() {
            if let Some(code) = v
                .active
                .code(hash)
                .or_else(|| v.frozen.as_ref().and_then(|m| m.code(hash)))
            {
                out[i] = Some(code.to_vec());
            } else {
                disk_indices.push(i);
                disk_hashes.push(hash);
            }
        }
        drop(v);
        if !disk_hashes.is_empty() {
            let fetched = self.inner.codes.get_many(&disk_hashes)?;
            for (idx, code) in disk_indices.into_iter().zip(fetched) {
                out[idx] = code;
            }
        }
        Ok(out)
    }

    /// Start writing the memtable to a segment if it is large or old
    /// enough. Called once the caller's own record of the applied blocks is
    /// written, so that a segment never holds a block the caller lost.
    pub(crate) fn flush_if_due(&self) -> Result<(), Error> {
        let inner = &*self.inner;
        let _w = inner.write.lock().unwrap();
        {
            let v = inner.view.load();
            let mem = &v.active;
            if mem.is_empty() {
                return Ok(());
            }
            let Some(head) = self.head() else {
                return Ok(());
            };
            // On the blocks spanned, or on size (looked at now and then).
            let spans = head.saturating_sub(mem.span().map_or(head, |span| span.0)) + 1;
            if spans < inner.opts.flush_blocks
                && (head % 16 != 0 || mem.bytes() < inner.opts.flush_bytes)
            {
                return Ok(());
            }
        }
        if !inner.opts.background {
            if inner.freeze() {
                inner.flush_frozen()?;
            }
            return Ok(());
        }
        // The flusher takes it from here; when it is still busy with the
        // previous memtable, wait, so that memory stays bounded.
        let mut g = inner.flush_lock.lock().unwrap();
        loop {
            inner.check_failed()?;
            if inner.freeze() {
                inner.flush_cv.notify_all();
                return Ok(());
            }
            if inner.view.load().active.is_empty() {
                return Ok(());
            }
            g = inner
                .flush_cv
                .wait_timeout(g, Duration::from_millis(200))
                .unwrap()
                .0;
        }
    }

    /// The slots of `address` holding a non-zero value at `h`.
    pub(crate) fn storage_slots(
        &self,
        address: &[u8; 32],
        h: u64,
    ) -> Result<Vec<([u8; 32], [u8; 32])>, Error> {
        let inner = &*self.inner;
        let v = inner.view.load_full();
        let (mut lo, mut hi) = ([0u8; 64], [0u8; 64]);
        lo[..32].copy_from_slice(address);
        hi[..32].copy_from_slice(address);
        // The first key after the address's.
        let mut hi = Some(hi);
        if let Some(h) = &mut hi {
            let mut i = 31;
            loop {
                h[i] = h[i].wrapping_add(1);
                if h[i] != 0 {
                    break;
                }
                if i == 0 {
                    hi = None;
                    break;
                }
                i -= 1;
            }
        }
        // Base files first, then segments oldest first: on a version held
        // twice the later input wins, and both hold the same value.
        let mut inputs = Vec::new();
        let first = v.base_index(1, &lo).unwrap_or(0);
        for b in v.base[1].iter().skip(first) {
            if hi.as_ref().is_some_and(|hi| b.first_key >= *hi) {
                break;
            }
            inputs.push(Cursor::new(b.file.clone(), Some(lo), hi, 0, h));
        }
        for s in &v.segs[1] {
            // (Segment filters are over whole keys: they cannot rule an
            // address out.)
            if s.lo <= h {
                inputs.push(Cursor::new(s.file.clone(), Some(lo), hi, 0, h));
            }
        }
        let mut slots: Vec<([u8; 32], [u8; 32])> = Vec::new();
        let mut it = MergeIter::new(inputs)?;
        // Versions come by slot then block: the last of a slot is its value.
        while let Some(r) = it.next()? {
            let slot: [u8; 32] = r.key[32..].try_into().unwrap();
            let Val::Storage(value) = r.val else {
                return Err(corrupt("account value in a storage file"));
            };
            match slots.last_mut() {
                Some(last) if last.0 == slot => last.1 = value,
                _ => slots.push((slot, value)),
            }
        }
        // The memtables hold the newest versions.
        let mut newer: HashMap<[u8; 32], [u8; 32]> = HashMap::new();
        for mem in v.frozen.iter().chain(std::iter::once(&v.active)) {
            for slot in mem.slots_of(address) {
                let mut key = lo;
                key[32..].copy_from_slice(&slot);
                if let Some((_, Val::Storage(value))) = mem.get(true, &key[..], h).found {
                    newer.insert(slot, value);
                }
            }
        }
        if !newer.is_empty() {
            for (slot, value) in slots.iter_mut() {
                if let Some(v) = newer.remove(slot) {
                    *value = v;
                }
            }
            slots.extend(newer);
            slots.sort_unstable();
        }
        slots.retain(|(_, value)| *value != [0u8; 32]);
        Ok(slots)
    }

    /// Write the memtable to segments now.
    pub(crate) fn flush(&self) -> Result<(), Error> {
        let inner = &*self.inner;
        let _w = inner.write.lock().unwrap();
        if inner.opts.background {
            // Hand it to the flusher and wait for it.
            let mut g = inner.flush_lock.lock().unwrap();
            loop {
                inner.check_failed()?;
                inner.freeze();
                inner.flush_cv.notify_all();
                let v = inner.view.load();
                if v.frozen.is_none() && v.active.is_empty() {
                    return Ok(());
                }
                drop(v);
                g = inner
                    .flush_cv
                    .wait_timeout(g, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
        }
        inner.flush_frozen()?;
        if inner.freeze() {
            inner.flush_frozen()?;
        }
        Ok(())
    }

    /// Hold back every change of the file set while the guard lives: the
    /// directory then is what a crash at this moment would leave.
    #[cfg(test)]
    pub(crate) fn hold_publication(&self) -> impl Drop + '_ {
        self.inner.state.lock().unwrap()
    }

    /// Merge segments until no level has `tiers` of them.
    #[cfg(test)]
    pub(crate) fn merge(&self) -> Result<(), Error> {
        while self.inner.merge_step()? {}
        Ok(())
    }

    /// Fold every segment into the base now, at the store's pace.
    pub(crate) fn rewrite_base(&self) -> Result<(), Error> {
        // The first pass may be the rest of one that was cut short, which
        // leaves what was flushed after it began.
        let resumed = self.inner.state.lock().unwrap().pass != [0; 2];
        self.inner.rewrite_pass()?;
        if resumed {
            self.inner.rewrite_pass()?;
        }
        Ok(())
    }

    /// Go back to block `block`: every version, block info and segment
    /// after it goes. A file that reaches above the block is written again
    /// without what comes after it, base files as well as segments, so the
    /// cost is the size of those files: the segments and, of the base, the
    /// files rewritten since that block. Returns the block the store is at
    /// (`block`, or its head if that is lower); the caller fetches the later
    /// ones again. Offline: the store must have no background work and an
    /// empty memtable.
    ///
    /// Files are trimmed one at a time, each replacing the one it comes
    /// from, so that the space needed is that of one file. In between the
    /// store holds some keys up to `block` and others beyond: the manifest
    /// says that a rewind is under way, a store in that state is opened by
    /// nothing but a rewind, and a rewind that was cut short is run again,
    /// to the same block or one below it.
    pub(crate) fn rewind(&self, block: u64) -> Result<u64, Error> {
        let inner = &*self.inner;
        if inner.opts.background {
            return Err(Error::UnSupported(
                "rewinding a store with background work".into(),
            ));
        }
        let _w = inner.write.lock().unwrap();
        let v = inner.view.load_full();
        if !v.active.is_empty() || v.frozen.is_some() {
            return Err(Error::UnSupported(
                "rewinding a store with a memtable".into(),
            ));
        }
        let Some(durable) = v.durable() else {
            return Err(Error::UnSupported("rewinding an empty store".into()));
        };
        let pending = inner.state.lock().unwrap().rewinding;
        if let Some(pending) = pending.filter(|pending| block > *pending) {
            return Err(Error::UnSupported(format!(
                "a rewind to block {pending} was cut short: files hold nothing above it any \
                 more, rewind to that block or below"
            )));
        }
        if pending.is_none() && block >= durable {
            return Ok(durable);
        }
        if v.blocks.count > 0 && block < v.blocks.first {
            return Err(Error::UnSupported(format!(
                "block {block} is below the first block of the archive"
            )));
        }
        drop(v);
        inner.set_rewinding(Some(block))?;
        let mut trimmed = (0usize, 0u64);
        for kind in 0..2 {
            // Segments wholly after the block go; those across it and the
            // base files that reach beyond it are written again.
            loop {
                let v = inner.view.load_full();
                let Some(seg) = v.segs[kind].iter().find(|s| s.hi > block).cloned() else {
                    break;
                };
                drop(v);
                let new = if seg.lo > block {
                    None
                } else {
                    inner.trim_segment(kind, &seg, block)?
                };
                {
                    let mut st = inner.state.lock().unwrap();
                    let mut nv = (*inner.view.load_full()).clone();
                    let at = nv.segs[kind]
                        .iter()
                        .position(|s| s.file.fid == seg.file.fid)
                        .ok_or_else(|| corrupt("segment vanished during a rewind"))?;
                    nv.segs[kind].splice(at..at + 1, new);
                    inner.publish(&mut st, nv, None)?;
                }
                remove_page_file(&inner.dir.join(&seg.name));
                trimmed = (trimmed.0 + 1, trimmed.1 + seg.file.data_len());
            }
            loop {
                let v = inner.view.load_full();
                let Some(old) = v.base[kind].iter().find(|b| b.hi > block).cloned() else {
                    break;
                };
                drop(v);
                let files = inner.trim_base(kind, &old, block)?;
                {
                    let mut st = inner.state.lock().unwrap();
                    let mut nv = (*inner.view.load_full()).clone();
                    let at = nv.base[kind]
                        .iter()
                        .position(|b| b.file.fid == old.file.fid)
                        .ok_or_else(|| corrupt("base file vanished during a rewind"))?;
                    nv.base[kind].splice(at..at + 1, files);
                    inner.publish(&mut st, nv, None)?;
                }
                remove_page_file(&inner.dir.join(&old.name));
                trimmed = (trimmed.0 + 1, trimmed.1 + old.file.data_len());
            }
        }
        let v = inner.view.load_full();
        let mut nv = (*v).clone();
        let cut = if v.blocks.last().is_some_and(|last| last > block) {
            Some(inner.blocks.cut(block)?)
        } else {
            None
        };
        if let Some(cut) = &cut {
            nv.blocks = cut.meta;
        }
        // Code is found by its hash: what later blocks brought stays.
        let side =
            cut.map(|cut| -> Result<_, Error> { Ok((cut, inner.codes.append([], side::LEVEL)?)) });
        {
            let mut st = inner.state.lock().unwrap();
            // A pass that was folding up to a block now gone starts anew.
            for target in st.pass.iter_mut() {
                if *target > block {
                    *target = 0;
                }
            }
            st.rewinding = None;
            inner.publish(&mut st, nv, side.transpose()?)?;
        }
        let land = inner.view.load().durable().unwrap_or(block);
        inner.next_block.store(land + 1, Ordering::Release);
        info!(
            target: "archive_v4",
            "rewound to block {land} (asked for {block}): {} files of {:.2} GiB written again or dropped",
            trimmed.0,
            trimmed.1 as f64 / (1u64 << 30) as f64
        );
        Ok(land)
    }

    /// Sizes for logs and tools: (base files, base bytes, segments, delta
    /// bytes, index bytes, filter bytes).
    pub(crate) fn sizes(&self) -> (usize, u64, usize, u64, u64, u64) {
        let v = self.inner.view.load();
        (
            v.base.iter().flatten().count(),
            v.base.iter().flatten().map(|b| b.file.data_len()).sum(),
            v.segs.iter().flatten().count(),
            v.segs.iter().flatten().map(|s| s.file.data_len()).sum(),
            index_bytes(&v),
            v.segs.iter().flatten().map(|s| s.bloom.mem_bytes()).sum(),
        )
    }

    /// Persist the current page-cache hot-page coordinates to disk if
    /// configured (graceful shutdown hook).
    pub(crate) fn save_page_cache_snapshot(&self) {
        self.inner.save_page_cache_snapshot("shutdown");
    }

    /// Persist the current page-cache hot-page coordinates with an explicit
    /// reason (`"warmup"`, `"shutdown"`, etc.).
    pub(crate) fn save_page_cache_snapshot_with_reason(&self, reason: &str) {
        self.inner.save_page_cache_snapshot(reason);
    }

    /// Report from the startup `LEAFAGE_V4_HOT_PAGES` warmup pass at open.
    pub(crate) fn page_cache_restore_report(&self) -> PageCacheRestoreReport {
        self.restore_report
    }

    /// Bounded sequential scan over the newest delta segments on local disk,
    /// extracting top hashed contract account keys (scored by distinct block
    /// touches across both storage and account families) and `(addr_key, slot_key)`
    /// pairs while strictly enforcing physical 4KiB-aligned I/O and record budgets.
    pub(crate) fn scan_recent_hot_keys(
        &self,
        max_blocks: u64,
        max_io_bytes: u64,
        max_accounts: usize,
        max_slots: usize,
        cancel: &AtomicBool,
    ) -> RecentHotKeys {
        use leafage_evm_types::H256;
        const ALIGN_U64: u64 = 4096;
        const SEQ_WIN_U64: u64 = 4 << 20;
        const MAX_SCANNED_RECORDS: u64 = 400_000;
        const MAX_SLOTS_PER_CONTRACT_PER_SEG: usize = 24;

        let mut out = RecentHotKeys::default();
        if max_blocks == 0 || max_io_bytes == 0 || (max_accounts == 0 && max_slots == 0) {
            return out;
        }
        let (storage_files, account_files, min_block) = {
            let v = self.inner.view.load();
            let Some(head) = v.durable() else {
                return out;
            };
            let min_block = head.saturating_sub(max_blocks.saturating_sub(1));
            let pick = |kind: usize| -> Vec<(Arc<PageFile>, u64)> {
                v.segs[kind]
                    .iter()
                    .rev()
                    .filter(|s| s.hi >= min_block)
                    .map(|s| (s.file.clone(), s.records.max(1)))
                    .collect()
            };
            (pick(1), pick(0), min_block)
        };

        let mut acct_blocks: HashMap<[u8; 32], Vec<u64>, ahash::RandomState> =
            HashMap::with_hasher(ahash::RandomState::default());
        let mut slot_scores: HashMap<([u8; 32], [u8; 32]), u32, ahash::RandomState> =
            HashMap::with_hasher(ahash::RandomState::default());

        // Reserve 25% of I/O and record budgets for account segments when both
        // segment families are present so storage segments never starve account-only
        // contracts.
        let (storage_io_cap, storage_rec_cap) = if !account_files.is_empty() && !storage_files.is_empty() {
            (
                ((max_io_bytes / 4).saturating_mul(3)).max(ALIGN_U64.min(max_io_bytes)),
                (MAX_SCANNED_RECORDS * 3 / 4).max(1),
            )
        } else {
            (max_io_bytes, MAX_SCANNED_RECORDS)
        };

        let scan_family =
            |files: Vec<(Arc<PageFile>, u64)>,
             is_storage: bool,
             io_cap: u64,
             rec_cap: u64,
             out: &mut RecentHotKeys,
             acct_blocks: &mut HashMap<[u8; 32], Vec<u64>, ahash::RandomState>,
             slot_scores: &mut HashMap<([u8; 32], [u8; 32]), u32, ahash::RandomState>| {
                for (file, seg_records) in files {
                    if cancel.load(Ordering::Relaxed)
                        || out.io_bytes + ALIGN_U64 > io_cap
                        || (out.scanned_records as u64) >= rec_cap
                    {
                        break;
                    }
                    let pages = file.index.pages();
                    if pages == 0 {
                        continue;
                    }
                    let rem_io = io_cap.saturating_sub(out.io_bytes);
                    let rem_rec = rec_cap.saturating_sub(out.scanned_records as u64).max(1);
                    let full_aligned = file.data_len().div_ceil(ALIGN_U64) * ALIGN_U64;
                    let stride_rec = (seg_records.div_ceil(rem_rec)) as usize;
                    let (stride, mut reader, sparse_mode) =
                        if full_aligned <= rem_io && stride_rec <= 1 {
                            (1usize, SeqReader::until(file.clone(), file.data_len()), false)
                        } else {
                            let avg_page_aligned = (((file.data_len() / (pages as u64))
                                + ALIGN_U64 * 2)
                                .div_ceil(ALIGN_U64)
                                * ALIGN_U64)
                                .max(ALIGN_U64);
                            let max_pages_io = (rem_io / avg_page_aligned) as usize;
                            if max_pages_io == 0 {
                                break;
                            }
                            let stride = pages.div_ceil(max_pages_io).max(stride_rec).max(2);
                            (stride, SeqReader::until(file.clone(), 0), true)
                        };

                    let prev_io = out.io_bytes;
                    let mut seg_charged_io = 0u64;
                    let mut last_win_end = 0u64;
                    let mut cur_addr = [0u8; 32];
                    let mut has_cur_addr = false;
                    let mut addr_blocks: Vec<u64> = Vec::new();
                    let mut cur_slot = [0u8; 32];
                    let mut cur_slot_count: u32 = 0;
                    let mut addr_slots: Vec<([u8; 32], u32)> = Vec::new();

                    let flush_storage_addr =
                        |acct_blocks: &mut HashMap<[u8; 32], Vec<u64>, ahash::RandomState>,
                         slot_scores: &mut HashMap<([u8; 32], [u8; 32]), u32, ahash::RandomState>,
                         cur_addr: &[u8; 32],
                         addr_blocks: &mut Vec<u64>,
                         cur_slot: &[u8; 32],
                         cur_slot_count: &mut u32,
                         addr_slots: &mut Vec<([u8; 32], u32)>| {
                            if *cur_slot_count > 0 {
                                addr_slots.push((*cur_slot, *cur_slot_count));
                                *cur_slot_count = 0;
                            }
                            if !addr_blocks.is_empty() {
                                addr_blocks.sort_unstable();
                                addr_blocks.dedup();
                                acct_blocks
                                    .entry(*cur_addr)
                                    .or_default()
                                    .extend_from_slice(addr_blocks);
                                addr_blocks.clear();
                            }
                            if !addr_slots.is_empty() {
                                if addr_slots.len() > MAX_SLOTS_PER_CONTRACT_PER_SEG {
                                    addr_slots.select_nth_unstable_by(
                                        MAX_SLOTS_PER_CONTRACT_PER_SEG,
                                        |a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)),
                                    );
                                    addr_slots.truncate(MAX_SLOTS_PER_CONTRACT_PER_SEG);
                                }
                                for (slot, cnt) in addr_slots.drain(..) {
                                    let entry = slot_scores.entry((*cur_addr, slot)).or_insert(0);
                                    *entry = entry.saturating_add(cnt);
                                }
                            }
                        };

                    let mut completed_any_page = false;
                    for page_idx in (0..pages).step_by(stride) {
                        if cancel.load(Ordering::Relaxed)
                            || (out.scanned_records as u64) >= rec_cap
                        {
                            break;
                        }
                        let (off, end) = file.index.range(page_idx);
                        if end > last_win_end || sparse_mode {
                            let wstart = off & !(ALIGN_U64 - 1);
                            let want = if sparse_mode {
                                (end - wstart).div_ceil(ALIGN_U64) * ALIGN_U64
                            } else {
                                ((file.data_len() - wstart).min(SEQ_WIN_U64).max(end - wstart))
                                    .div_ceil(ALIGN_U64)
                                    * ALIGN_U64
                            };
                            if prev_io + seg_charged_io + want > io_cap {
                                break;
                            }
                            seg_charged_io += want;
                            last_win_end = wstart + want;
                        }
                        let Ok(raw_page) = reader.page(page_idx) else {
                            out.had_error = true;
                            break;
                        };
                        completed_any_page = true;
                        out.scanned_pages += 1;
                        let decode_res = codec::for_each(raw_page, is_storage, |key, block, val| {
                            if (out.scanned_records as u64) >= rec_cap {
                                return;
                            }
                            out.scanned_records += 1;
                            if block < min_block {
                                return;
                            }
                            if !is_storage {
                                if let Val::Account { code_hash, .. } = val {
                                    if code_hash != codec::KECCAK_EMPTY && code_hash != [0u8; 32] {
                                        let mut addr = [0u8; 32];
                                        addr.copy_from_slice(&key[..32]);
                                        acct_blocks.entry(addr).or_default().push(block);
                                    }
                                }
                                return;
                            }
                            let mut addr = [0u8; 32];
                            addr.copy_from_slice(&key[..32]);
                            if !has_cur_addr || addr != cur_addr {
                                if has_cur_addr {
                                    flush_storage_addr(
                                        acct_blocks,
                                        slot_scores,
                                        &cur_addr,
                                        &mut addr_blocks,
                                        &cur_slot,
                                        &mut cur_slot_count,
                                        &mut addr_slots,
                                    );
                                }
                                cur_addr = addr;
                                has_cur_addr = true;
                            }
                            addr_blocks.push(block);
                            if max_slots > 0 {
                                let mut slot = [0u8; 32];
                                slot.copy_from_slice(&key[32..64]);
                                if cur_slot_count > 0 && slot == cur_slot {
                                    cur_slot_count = cur_slot_count.saturating_add(1);
                                } else {
                                    if cur_slot_count > 0 {
                                        addr_slots.push((cur_slot, cur_slot_count));
                                    }
                                    cur_slot = slot;
                                    cur_slot_count = 1;
                                }
                            }
                        });
                        if decode_res.is_err() {
                            out.had_error = true;
                            break;
                        }
                    }
                    if is_storage && has_cur_addr {
                        flush_storage_addr(
                            acct_blocks,
                            slot_scores,
                            &cur_addr,
                            &mut addr_blocks,
                            &cur_slot,
                            &mut cur_slot_count,
                            &mut addr_slots,
                        );
                    }
                    out.io_bytes = prev_io + seg_charged_io.max(reader.io_bytes);
                    if completed_any_page {
                        out.scanned_segments += 1;
                    }
                }
            };

        scan_family(
            storage_files,
            true,
            storage_io_cap,
            storage_rec_cap,
            &mut out,
            &mut acct_blocks,
            &mut slot_scores,
        );
        scan_family(
            account_files,
            false,
            max_io_bytes,
            MAX_SCANNED_RECORDS,
            &mut out,
            &mut acct_blocks,
            &mut slot_scores,
        );

        if max_accounts > 0 && !acct_blocks.is_empty() {
            let mut ranked: Vec<(H256, u32)> = acct_blocks
                .into_iter()
                .filter_map(|(k, mut blocks)| {
                    blocks.sort_unstable();
                    blocks.dedup();
                    let touches = blocks.len() as u32;
                    (touches > 0).then_some((H256::from(k), touches))
                })
                .collect();
            let cmp = |a: &(H256, u32), b: &(H256, u32)| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0));
            if ranked.len() > max_accounts {
                ranked.select_nth_unstable_by(max_accounts, cmp);
                ranked.truncate(max_accounts);
            }
            ranked.sort_unstable_by(cmp);
            out.accounts = ranked;
        }

        if max_slots > 0 && !slot_scores.is_empty() {
            let mut ranked: Vec<((H256, H256), u32)> = slot_scores
                .into_iter()
                .map(|((a, s), c)| ((H256::from(a), H256::from(s)), c))
                .collect();
            let cmp = |a: &((H256, H256), u32), b: &((H256, H256), u32)| {
                b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))
            };
            if ranked.len() > max_slots {
                ranked.select_nth_unstable_by(max_slots, cmp);
                ranked.truncate(max_slots);
            }
            ranked.sort_unstable_by(cmp);
            out.slots = ranked;
        }

        out
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        {
            let _g = self.inner.flush_lock.lock().unwrap();
            self.inner.flush_cv.notify_all();
        }
        {
            let _g = self.inner.merge_lock.lock().unwrap();
            self.inner.merge_cv.notify_all();
        }
        {
            let mut woken = self.inner.code_lock.lock().unwrap();
            *woken = true;
            self.inner.code_cv.notify_all();
        }
        {
            let mut woken = self.inner.rewrite_lock.lock().unwrap();
            *woken = true;
            self.inner.rewrite_cv.notify_all();
        }
        {
            let mut woken = self.inner.snapshot_wake_lock.lock().unwrap();
            *woken = true;
            self.inner.snapshot_wake_cv.notify_all();
        }
        for t in self.threads.lock().unwrap().drain(..) {
            let _ = t.join();
        }
        self.inner.save_page_cache_snapshot("shutdown");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// (storage, key, block) -> value.
    pub(crate) type Model = BTreeMap<(bool, [u8; 64], u64), Val>;

    pub(crate) struct Rng(pub(crate) u64);

    impl Rng {
        pub(crate) fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        pub(crate) fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    pub(crate) fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("leafage-v4-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Small thresholds, so that a few thousand versions exercise every
    /// layer and several base files.
    pub(crate) fn small_options() -> Options {
        Options {
            budget_bytes: 256 << 20,
            flush_bytes: 1 << 30,
            flush_blocks: 16,
            tiers: 3,
            base_file_bytes: 48 << 10,
            base_level: 3,
            rewrite_bytes_per_sec: 0.0,
            delta_ratio: 0.3,
            delta_min_bytes: 0,
            delta_filter_bytes: u64::MAX,
            code_map_min_codes: 0,
            block_cache_bytes: 1 << 20,
            max_page_cache_bytes: 0,
            rewrite_check: Duration::from_millis(20),
            pause_reads_per_sec: 0.0,
            resume_after: Duration::ZERO,
            rewrite_jitter: 0.0,
            background_nice: 0,
            background: false,
            page_cache_snapshot_path: None,
        }
    }

    /// The hash of address `a`: spread over the key space, a few sharing
    /// their first bytes.
    pub(crate) fn address(a: u64) -> [u8; 32] {
        let mut r = Rng(a.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut k = [0u8; 32];
        for b in k.iter_mut() {
            *b = r.next() as u8;
        }
        if a % 5 == 0 {
            k[..10].fill(0x77);
        }
        k
    }

    pub(crate) fn slot_key(a: u64, s: u64) -> [u8; 64] {
        let mut r = Rng((a << 20 ^ s).wrapping_mul(0xd6e8_feb8_6659_fd93) | 1);
        let mut k = [0u8; 64];
        k[..32].copy_from_slice(&address(a));
        for b in k[32..].iter_mut() {
            *b = r.next() as u8;
        }
        k
    }

    fn word(r: &mut Rng) -> [u8; 32] {
        let mut w = [0u8; 32];
        match r.below(4) {
            0 => {}
            1 => w[31] = r.next() as u8,
            2 => w[20..].iter_mut().for_each(|b| *b = r.next() as u8),
            _ => w.iter_mut().for_each(|b| *b = r.next() as u8),
        }
        w
    }

    /// The versions of one block: accounts and slots, one per key. Address 0
    /// is a large contract; a few keys change in most blocks.
    pub(crate) fn block_diff(
        r: &mut Rng,
        block: u64,
    ) -> (Vec<([u8; 32], Val)>, Vec<([u8; 64], [u8; 32])>) {
        let mut accounts: BTreeMap<[u8; 32], Val> = BTreeMap::new();
        let mut slots: BTreeMap<[u8; 64], [u8; 32]> = BTreeMap::new();
        for _ in 0..r.below(6) {
            let a = if r.below(3) == 0 { 1 } else { r.below(120) };
            let val = if r.below(15) == 0 {
                Val::Deleted
            } else {
                Val::Account {
                    nonce: block / (1 + a % 3),
                    balance: word(r),
                    code_hash: if a % 4 == 0 {
                        codec::KECCAK_EMPTY
                    } else {
                        address(a + 1000)
                    },
                }
            };
            accounts.insert(address(a), val);
        }
        for _ in 0..r.below(40) {
            let key = match r.below(10) {
                0..=4 => slot_key(0, r.below(3000)),
                5 => slot_key(7, 1),
                _ => slot_key(1 + r.below(60), r.below(12)),
            };
            slots.insert(key, word(r));
        }
        (accounts.into_iter().collect(), slots.into_iter().collect())
    }

    pub(crate) fn apply_block(store: &Store, model: &mut Model, r: &mut Rng, block: u64) {
        let (accounts, slots) = block_diff(r, block);
        store.apply(block, &accounts, &slots).unwrap();
        store.flush_if_due().unwrap();
        for (a, v) in accounts {
            let mut k = [0u8; 64];
            k[..32].copy_from_slice(&a);
            model.insert((false, k, block), v);
        }
        for (k, v) in slots {
            model.insert((true, k, block), Val::Storage(v));
        }
    }

    /// Read every key at heights around each of its versions and compare
    /// with the model; returns (reads, reads whose `next` was exact).
    pub(crate) fn check(store: &Store, model: &Model, head: u64) -> (u64, u64) {
        let mut keys: Vec<(bool, [u8; 64])> = model.keys().map(|k| (k.0, k.1)).collect();
        keys.dedup();
        let (mut reads, mut exact) = (0u64, 0u64);
        let mut probe = |storage: bool, key: &[u8; 64], h: u64| {
            let k = key_len(storage);
            let want = model
                .range((storage, *key, 0)..=(storage, *key, h))
                .next_back()
                .map(|(kb, v)| (kb.2, *v));
            let true_next = model
                .range((storage, *key, h + 1)..=(storage, *key, u64::MAX))
                .next()
                .map_or(u64::MAX, |(kb, _)| kb.2);
            let got = store.get(storage, &key[..k], h).unwrap();
            assert_eq!(
                got.found,
                want,
                "storage {storage} key {:x?} at {h}",
                &key[..4]
            );
            assert!(
                got.next > h && got.next <= true_next,
                "next {} for a read at {h}, real next {true_next}",
                got.next
            );
            reads += 1;
            exact += (got.next == true_next) as u64;
        };
        for (storage, key) in &keys {
            let blocks: Vec<u64> = model
                .range((*storage, *key, 0)..=(*storage, *key, u64::MAX))
                .map(|(kb, _)| kb.2)
                .collect();
            let mut heights = vec![0, head, head + 3];
            // Every version of a key with few, the ends of a long history.
            let pick: Vec<u64> = if blocks.len() <= 8 {
                blocks.clone()
            } else {
                blocks
                    .iter()
                    .copied()
                    .step_by(blocks.len() / 6)
                    .chain(blocks.last().copied())
                    .collect()
            };
            for b in pick {
                heights.extend([b.saturating_sub(1), b, b + 1]);
            }
            heights.sort_unstable();
            heights.dedup();
            for h in heights {
                probe(*storage, key, h);
            }
        }
        // Keys never written: next to written ones, and anywhere.
        let mut r = Rng(head | 1);
        for i in 0..400u64 {
            let mut key = if i % 2 == 0 {
                slot_key(r.below(70), 5000 + i)
            } else {
                keys[r.below(keys.len() as u64) as usize].1
            };
            key[63] ^= 0x5a;
            key[40] = key[40].wrapping_add(i as u8);
            if !model.contains_key(&(true, key, 0))
                && model
                    .range((true, key, 0)..=(true, key, u64::MAX))
                    .next()
                    .is_none()
            {
                probe(true, &key, r.below(head + 2));
            }
        }
        (reads, exact)
    }

    fn check_slots(store: &Store, model: &Model, a: u64, h: u64) {
        let addr = address(a);
        let mut want: BTreeMap<[u8; 32], [u8; 32]> = BTreeMap::new();
        let (mut lo, mut hi) = ([0u8; 64], [0xffu8; 64]);
        lo[..32].copy_from_slice(&addr);
        hi[..32].copy_from_slice(&addr);
        for ((_, key, block), val) in model.range((true, lo, 0)..=(true, hi, u64::MAX)) {
            if *block <= h {
                let Val::Storage(v) = val else { unreachable!() };
                want.insert(key[32..].try_into().unwrap(), *v);
            }
        }
        want.retain(|_, v| *v != [0u8; 32]);
        let got = store.storage_slots(&addr, h).unwrap();
        let want: Vec<_> = want.into_iter().collect();
        if got != want {
            let g: BTreeMap<_, _> = got.iter().cloned().collect();
            let w: BTreeMap<_, _> = want.iter().cloned().collect();
            for (k, v) in &w {
                if g.get(k) != Some(v) {
                    eprintln!(
                        "slot {:x?}: want {:x?} got {:x?}",
                        &k[..4],
                        &v[28..],
                        g.get(k).map(|x| x[28..].to_vec())
                    );
                }
            }
            for k in g.keys().filter(|k| !w.contains_key(*k)) {
                eprintln!("slot {:x?}: unexpected", &k[..4]);
            }
            panic!("slots of {a} at {h}: {} vs {}", got.len(), want.len());
        }
    }

    /// Apply the model's blocks above the store's durable head again: what
    /// the node does after a restart, with the blocks it fetches again.
    fn replay(store: &Store, model: &Model, head: u64) {
        let from = store.durable().map_or(0, |d| d + 1);
        for block in from..=head {
            let mut accounts = Vec::new();
            let mut slots = Vec::new();
            for ((storage, key, b), val) in model.iter() {
                if *b != block {
                    continue;
                }
                match (storage, val) {
                    (true, Val::Storage(v)) => slots.push((*key, *v)),
                    (false, v) => accounts.push((key[..32].try_into().unwrap(), *v)),
                    _ => unreachable!(),
                }
            }
            store.apply(block, &accounts, &slots).unwrap();
        }
    }

    /// A base rewrite pass that was cut short goes on with the files it had
    /// not reached, and leaves the ones it had rewritten as they are, though
    /// segments flushed since are above them.
    #[test]
    fn interrupted_rewrite_pass_resumes() {
        let dir = test_dir("resume-pass");
        Store::create(&dir).unwrap();
        let store = Store::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut r = Rng(0x0dd_ba11_5eed);
        let mut head = 0;
        let mut blocks = |store: &Store, model: &mut Model, n: u64| {
            for _ in 0..n {
                head += 1;
                apply_block(store, model, &mut r, head);
            }
            store.flush().unwrap();
            head
        };
        blocks(&store, &mut model, 300);
        store.rewrite_base().unwrap();
        blocks(&store, &mut model, 90);

        // The pass starts on the storage files and gets through the first.
        let inner = &store.inner;
        let v = inner.view.load_full();
        assert!(v.base[1].len() >= 3, "{} base files", v.base[1].len());
        let target = v.segs[1].iter().map(|s| s.hi).max().unwrap();
        inner.set_pass(1, target).unwrap();
        let first = v.base[1][0].clone();
        let n = inner
            .rewrite_range(1, Some(&first), &mut Throttle::new(inner))
            .unwrap();
        assert!(n >= 1);
        let names = |v: &View, range: std::ops::Range<usize>| -> Vec<String> {
            v.base[1][range].iter().map(|b| b.name.clone()).collect()
        };
        let v = inner.view.load_full();
        let (done, behind) = (names(&v, 0..n), names(&v, n..v.base[1].len()));
        assert!(!behind.is_empty());
        assert!(v.segs[1].iter().any(|s| s.hi <= target), "segments kept");

        // More blocks are flushed, and the node stops.
        let head = blocks(&store, &mut model, 40);
        drop(store);
        let store = Store::open(&dir, small_options()).unwrap();
        let inner = &store.inner;
        assert_eq!(inner.state.lock().unwrap().pass, [0, target]);
        inner.rewrite_pass().unwrap();
        let v = inner.view.load_full();
        let now = names(&v, 0..v.base[1].len());
        for name in &done {
            assert!(now.contains(name), "{name} was rewritten again");
        }
        for name in &behind {
            assert!(!now.contains(name), "{name} was left behind");
        }
        // What the pass was after is folded; what came later is delta.
        assert!(v.base[1].iter().all(|b| b.hi >= target));
        assert!(v.segs[1].iter().all(|s| s.hi > target));
        assert!(!v.segs[1].is_empty());
        assert_eq!(inner.state.lock().unwrap().pass, [0, 0]);
        check(&store, &model, head);
        check_slots(&store, &model, 0, head);

        // The next pass takes everything.
        store.rewrite_base().unwrap();
        assert_eq!(store.sizes().2, 0, "every segment folded");
        check(&store, &model, head);
        drop(store);
        let store = Store::open(&dir, small_options()).unwrap();
        check(&store, &model, head);
    }

    #[test]
    fn layers_agree_with_a_model_through_flush_merge_rewrite_and_reopen() {
        let dir = test_dir("model");
        Store::create(&dir).unwrap();
        let mut store = Store::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut r = Rng(0x1234_5678_9abc_def1);
        let mut head = 0;
        for round in 0..6 {
            for _ in 0..90 {
                head += 1;
                apply_block(&store, &mut model, &mut r, head);
                if head % 7 == 0 {
                    // An empty block only moves the head.
                    head += 1;
                    store.apply(head, &[], &[]).unwrap();
                    store.flush_if_due().unwrap();
                }
            }
            assert_eq!(store.head(), Some(head));
            check(&store, &model, head);
            check_slots(&store, &model, 0, head);
            check_slots(&store, &model, 0, head / 2);
            check_slots(&store, &model, 7, head);
            match round {
                0 => store.merge().unwrap(),
                1 => {
                    // First base: everything flushed so far.
                    store.rewrite_base().unwrap();
                    let (files, bytes, ..) = store.sizes();
                    assert!(files >= 3, "{files} base files, {bytes} bytes");
                }
                2 => {
                    store.flush().unwrap();
                    store.merge().unwrap();
                }
                3 => {
                    store.rewrite_base().unwrap();
                    // Only what was flushed after the rewrite began is delta.
                    assert!(store.inner.view.load().delta(1).count() <= 1);
                }
                4 => {
                    // Restart: the memtable is gone, its blocks come again.
                    drop(store);
                    store = Store::open(&dir, small_options()).unwrap();
                    assert!(store.durable().unwrap() < head);
                    replay(&store, &model, head);
                }
                _ => {
                    store.flush().unwrap();
                    store.rewrite_base().unwrap();
                    assert_eq!(store.sizes().2, 0, "every segment folded");
                }
            }
            let (reads, exact) = check(&store, &model, head);
            // Once everything is in the base, the span of an answer is exact
            // (a segment above the read height only gives its first block).
            if round == 5 {
                assert!(exact * 100 >= reads * 99, "{exact} of {reads} spans exact");
            }
            check_slots(&store, &model, 0, head);
            check_slots(&store, &model, 3, head - 40);
        }
        // Writing at or below the head is refused; the head block again is not.
        let key = slot_key(2, 2);
        assert!(store.apply(head - 5, &[], &[(key, [1; 32])]).is_err());
        store.apply(head + 1, &[], &[(key, [1; 32])]).unwrap();
        store.apply(head + 1, &[], &[(key, [2; 32])]).unwrap();
        assert_eq!(
            store.get(true, &key, head + 1).unwrap().found,
            Some((head + 1, Val::Storage([2; 32])))
        );
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The newest version of every key of a kind in the model, in key order.
    fn newest(model: &Model, storage: bool) -> Vec<([u8; 64], u64, Val)> {
        let mut out: Vec<([u8; 64], u64, Val)> = Vec::new();
        for ((_, key, block), val) in
            model.range((storage, [0u8; 64], 0)..=(storage, [0xffu8; 64], u64::MAX))
        {
            match out.last_mut() {
                Some(last) if last.0 == *key => *last = (*key, *block, *val),
                _ => out.push((*key, *block, *val)),
            }
        }
        out
    }

    fn scan_latest(store: &Store, storage: bool) -> Vec<([u8; 64], u64, Val)> {
        let mut scan = store.latest(storage).unwrap();
        let mut out = Vec::new();
        while let Some(r) = scan.next().unwrap() {
            out.push((r.key, r.block, r.val));
        }
        out
    }

    #[test]
    fn latest_gives_the_newest_version_of_every_key_from_every_layer() {
        let dir = test_dir("latest");
        Store::create(&dir).unwrap();
        let mut store = Store::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut r = Rng(0x0dd5_eed5_1a7e_5c4e);
        let mut head = 1;
        apply_block(&store, &mut model, &mut r, head);
        // The scans read the files: blocks only in memory are refused.
        assert!(store.latest(false).is_err() && store.codes().is_err());
        for round in 0..5 {
            for _ in 0..70 {
                head += 1;
                apply_block(&store, &mut model, &mut r, head);
            }
            store.flush().unwrap();
            match round {
                // Segments only.
                0 => {}
                // A base of several files, and nothing else.
                1 => {
                    store.rewrite_base().unwrap();
                    let (files, _, segments, ..) = store.sizes();
                    assert!(
                        files >= 3 && segments == 0,
                        "{files} files, {segments} segments"
                    );
                }
                // The base and merged segments.
                2 => store.merge().unwrap(),
                // A reopen in between.
                3 => {
                    drop(store);
                    store = Store::open(&dir, small_options()).unwrap();
                }
                _ => {}
            }
            let (files, _, segments, ..) = store.sizes();
            for storage in [false, true] {
                assert_eq!(
                    scan_latest(&store, storage),
                    newest(&model, storage),
                    "round {round}, storage {storage}: {files} base files, {segments} segments"
                );
            }
        }
        // A rewind cut short leaves files at different heights.
        store.inner.set_rewinding(Some(head - 10)).unwrap();
        assert!(store.latest(false).is_err() && store.codes().is_err());
        store.inner.set_rewinding(None).unwrap();
        assert!(store.latest(true).is_ok());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codes_come_once_in_hash_order() {
        let dir = test_dir("codes");
        Store::create(&dir).unwrap();
        let mut store = Store::open(&dir, small_options()).unwrap();
        // Codes 1 and 2 of each group share the first 8 bytes of their hash.
        let code = |group: u8, i: u8| -> ([u8; 32], Arc<[u8]>) {
            let mut hash = [0u8; 32];
            hash[0] = group;
            hash[31] = i;
            (hash, Arc::from(vec![group ^ i; i as usize * 7 + 1]))
        };
        let batches = [
            vec![code(9, 3), code(1, 7)],
            vec![code(9, 1), code(5, 2)],
            // Code 9/3 again.
            vec![code(1, 2), code(9, 2), code(9, 3)],
        ];
        let scan = |store: &Store| {
            let mut scan = store.codes().unwrap();
            let mut out = Vec::new();
            while let Some((hash, code)) = scan.next().unwrap() {
                out.push((hash, Arc::<[u8]>::from(code)));
            }
            out
        };
        let mut want = BTreeMap::new();
        for (n, codes) in batches.iter().enumerate() {
            store
                .commit(&[(n as u64 + 1, &[], &[])], &[], codes)
                .unwrap();
            assert!(
                store.codes().is_err(),
                "the codes of block {} are in memory",
                n + 1
            );
            store.flush().unwrap();
            want.extend(codes.iter().cloned());
            assert_eq!(scan(&store), want.clone().into_iter().collect::<Vec<_>>());
        }
        // After a reopen they come from the sorted table.
        drop(store);
        store = Store::open(&dir, small_options()).unwrap();
        assert_eq!(scan(&store), want.into_iter().collect::<Vec<_>>());
        // Code without a block is only in memory too.
        store.commit(&[], &[], &[code(3, 1)]).unwrap();
        assert!(store.codes().is_err());
        drop(store);
        // A record whose hash is not the one its index entry has.
        let damaged = |file: &str, from: [u8; 32], to: [u8; 32]| {
            let path = dir.join(file);
            let good = std::fs::read(&path).unwrap();
            let mut bad = good.clone();
            let at = bad.windows(32).position(|w| w == from).unwrap();
            bad[at..at + 32].copy_from_slice(&to);
            std::fs::write(&path, bad).unwrap();
            let store = Store::open(&dir, small_options()).unwrap();
            let mut scan = store.codes().unwrap();
            let err = loop {
                match scan.next() {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("{file}: the damaged record was read as a code"),
                    Err(e) => break e,
                }
            };
            assert!(err.to_string().contains("points at another code"), "{err}");
            drop(store);
            std::fs::write(&path, good).unwrap();
        };
        // In the record, past the 8 bytes the table in memory has.
        let mut other = code(9, 3).0;
        other[31] ^= 0x40;
        damaged("code.dat", code(9, 3).0, other);
        // In the index: an entry with the hash of another code is read, not
        // dropped as a repeat.
        // Code 1/2 came after 1/7: its entry sorts after the real one.
        damaged("code.idx", code(1, 2).0, code(1, 7).0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rewind_drops_later_versions_from_every_layer() {
        let dir = test_dir("rewind");
        Store::create(&dir).unwrap();
        let store = Store::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut r = Rng(77);
        for block in 1..=150 {
            apply_block(&store, &mut model, &mut r, block);
        }
        store.rewrite_base().unwrap();
        for block in 151..=260 {
            apply_block(&store, &mut model, &mut r, block);
        }
        store.flush().unwrap();
        drop(store);
        // Into the delta, to the very block, in the middle of a segment or
        // at its end; a block at or above the head changes nothing.
        let mut head = 260;
        for target in [233, 201, 201, 300] {
            let store = Store::open(&dir, small_options()).unwrap();
            let landed = store.rewind(target).unwrap();
            assert_eq!(landed, target.min(head));
            assert_eq!(store.durable(), Some(landed));
            assert_eq!(store.head(), Some(landed));
            head = landed;
            model.retain(|k, _| k.2 <= head);
            check(&store, &model, head);
            check_slots(&store, &model, 0, head);
            drop(store);
        }
        // Into the base, which holds the blocks flushed before it was
        // rewritten (144 of the 150, in memtables of 16): its files are
        // written again without what came after the block.
        {
            let store = Store::open(&dir, small_options()).unwrap();
            assert_eq!(store.rewind(120).unwrap(), 120);
            head = 120;
            model.retain(|k, _| k.2 <= head);
            assert_eq!(store.sizes().2, 0, "no segment is left");
            let v = store.inner.view.load_full();
            assert!(v.base.iter().flatten().all(|b| b.hi == 120));
            check(&store, &model, head);
            check_slots(&store, &model, 0, head);
            drop(v);
            drop(store);
            let store = Store::open(&dir, small_options()).unwrap();
            assert_eq!(store.head(), Some(120));
            check(&store, &model, head);
        }
        // A rewind that was cut short after its first base file: the store
        // is opened by nothing but a rewind, to that block or below, which
        // then goes on.
        {
            let store = Store::open(&dir, small_options()).unwrap();
            let inner = &store.inner;
            inner.set_rewinding(Some(100)).unwrap();
            let v = inner.view.load_full();
            let old = v.base[1][0].clone();
            let files = inner.trim_base(1, &old, 100).unwrap();
            {
                let mut st = inner.state.lock().unwrap();
                let mut nv = (*v).clone();
                nv.base[1].splice(0..1, files);
                inner.publish(&mut st, nv, None).unwrap();
            }
            remove_page_file(&dir.join(&old.name));
            drop(v);
            drop(store);
            let mut serving = small_options();
            serving.background = true;
            assert!(Store::open(&dir, serving).is_err());
            let store = Store::open(&dir, small_options()).unwrap();
            assert!(store.rewind(110).is_err());
            assert_eq!(store.rewind(100).unwrap(), 100);
            head = 100;
            model.retain(|k, _| k.2 <= head);
            check(&store, &model, head);
            check_slots(&store, &model, 0, head);
            drop(store);
            let mut serving = small_options();
            serving.background = true;
            drop(Store::open(&dir, serving).unwrap());
        }
        // A different chain grows from the rewind point.
        let store = Store::open(&dir, small_options()).unwrap();
        let mut r = Rng(4242);
        for block in store.durable().map_or(0, |d| d + 1)..=220 {
            apply_block(&store, &mut model, &mut r, block);
        }
        store.flush().unwrap();
        store.rewrite_base().unwrap();
        check(&store, &model, 220);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The table of the codes is saved from the number set on, and not at
    /// all by default; a store answers alike.
    #[test]
    fn the_code_table_is_saved_when_it_is_set() {
        let dir = test_dir("code-map");
        let file = dir.join("code.map");
        Store::create(&dir).unwrap();
        let code = |i: u64| -> ([u8; 32], Arc<[u8]>) {
            let mut hash = [0xc0u8; 32];
            hash[..8].copy_from_slice(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
            (hash, Arc::from(vec![i as u8; i as usize % 90 + 1]))
        };
        let mut n = 0u64;
        let mut open = |min_codes: u64, blocks: u64| {
            let store = Store::open(
                &dir,
                Options {
                    code_map_min_codes: min_codes,
                    ..small_options()
                },
            )
            .unwrap();
            for _ in 0..blocks {
                n += 1;
                store.commit(&[(n, &[], &[])], &[], &[code(n)]).unwrap();
            }
            store.flush().unwrap();
            for i in 1..=n {
                assert_eq!(store.code(&code(i).0).unwrap(), Some(code(i).1.to_vec()));
            }
            assert_eq!(store.code(&code(n + 1).0).unwrap(), None);
            drop(store);
            file.exists()
        };
        assert!(!open(0, 40));
        assert!(!open(41, 0));
        assert!(open(40, 0));
        let saved = std::fs::read(&file).unwrap();
        assert!(open(0, 20));
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        assert!(open(40, 20));
        assert_ne!(std::fs::read(&file).unwrap(), saved);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The table is saved on a thread of the store, which waits as the
    /// other background work while lookups are busy, but not until ever
    /// more codes are in memory.
    #[test]
    fn the_code_table_is_saved_when_the_lookups_are_quiet_or_it_is_overdue() {
        let dir = test_dir("code-map-gate");
        let file = dir.join("code.map");
        Store::create(&dir).unwrap();
        let mut opts = small_options();
        opts.background = true;
        opts.flush_blocks = 1000;
        opts.delta_min_bytes = 1 << 40;
        opts.pause_reads_per_sec = 100.0;
        opts.resume_after = Duration::from_secs(3600);
        opts.code_map_min_codes = 20;
        let store = Store::open(&dir, opts).unwrap();
        let inner = &store.inner;
        let code = |i: u64| -> ([u8; 32], Arc<[u8]>) {
            let mut hash = [0xc0u8; 32];
            hash[..8].copy_from_slice(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
            (hash, Arc::from(vec![i as u8; i as usize % 90 + 1]))
        };
        let add = |from: u64, to: u64| {
            for n in from..=to {
                store.commit(&[(n, &[], &[])], &[], &[code(n)]).unwrap();
            }
            store.flush().unwrap();
        };
        let saved_within = |limit: Duration| {
            let started = Instant::now();
            while !file.exists() && started.elapsed() < limit {
                std::thread::sleep(Duration::from_millis(10));
            }
            file.exists()
        };
        // Busy for a second, and to be quiet for an hour before it goes on.
        std::thread::sleep(GATE_SAMPLE);
        inner.lookup_reads.fetch_add(1000, Ordering::Relaxed);
        add(1, 20);
        assert!(!saved_within(Duration::from_millis(2500)));
        assert!(!rewrite_overdue(inner.delta_load()));
        // As many codes again came while it waited: it goes on.
        add(21, 39);
        assert!(!inner.codes.save_overdue());
        add(40, 40);
        assert!(saved_within(Duration::from_secs(5)));
        for i in 1..=40 {
            assert_eq!(store.code(&code(i).0).unwrap(), Some(code(i).1.to_vec()));
        }
        drop(store);
        // Closing the store ends a merge that waits.
        std::fs::remove_file(&file).unwrap();
        let mut opts = small_options();
        opts.background = true;
        opts.pause_reads_per_sec = 100.0;
        opts.resume_after = Duration::from_secs(3600);
        opts.delta_min_bytes = 1 << 40;
        opts.code_map_min_codes = 41;
        let store = Store::open(&dir, opts).unwrap();
        std::thread::sleep(GATE_SAMPLE);
        store.inner.lookup_reads.fetch_add(1000, Ordering::Relaxed);
        store.commit(&[(41, &[], &[])], &[], &[code(41)]).unwrap();
        store.flush().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        drop(store);
        assert!(started.elapsed() <= GATE_SAMPLE + Duration::from_millis(1000));
        assert!(!file.exists());
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_large_code_table_in_memory_is_warned_of() {
        let step = CODES_HELD_WARN;
        let serving = Options {
            background: true,
            ..small_options()
        };
        assert!(!codes_held_warning(&serving, 0, step - 1));
        assert!(codes_held_warning(&serving, step - 1, step));
        assert!(!codes_held_warning(&serving, step, 2 * step - 1));
        assert!(codes_held_warning(&serving, 0, 5 * step));
        // To be saved, or nobody is served.
        let saved = Options {
            code_map_min_codes: 1,
            ..serving
        };
        assert!(!codes_held_warning(&saved, 0, step));
        assert!(!codes_held_warning(&small_options(), 0, step));
    }

    /// Block infos and code go through the memtable into their files with
    /// the versions of the same flush, are read from either, and what was
    /// not flushed is gone after a reopen.
    #[test]
    fn blocks_and_code_commit_with_their_segments() {
        let dir = test_dir("side");
        Store::create(&dir).unwrap();
        let rec = |n: u64, fork: u8| -> BlockRec {
            let mut hash = [fork; 32];
            hash[..8].copy_from_slice(&n.to_be_bytes());
            (hash, Arc::from(vec![n as u8; (n % 50) as usize + 1]))
        };
        let code = |i: u64| -> ([u8; 32], Arc<[u8]>) {
            let mut hash = [0xc0u8; 32];
            hash[..8].copy_from_slice(&i.to_be_bytes());
            (hash, Arc::from(vec![i as u8; i as usize % 90 + 1]))
        };
        let write = |store: &Store, n: u64, fork: u8| -> Result<(), Error> {
            let slot = (slot_key(1, n % 5), [n as u8; 32]);
            // Every third block has no versions; one in seven no info.
            let versions: Vec<BlockVersions> = if n % 3 == 0 {
                vec![(n, &[], &[])]
            } else {
                vec![(n, &[], std::slice::from_ref(&slot))]
            };
            let blocks: Vec<(u64, BlockRec)> = if n % 7 == 6 {
                Vec::new()
            } else {
                vec![(n, rec(n, fork))]
            };
            store.commit(&versions, &blocks, &[code(n / 4)])
        };
        let check = |store: &Store, last: u64, fork_from: u64| {
            assert_eq!(store.head(), Some(last));
            let mut hashes = Vec::new();
            store
                .scan_block_prefixes(0, u64::MAX, &mut |n, prefix| {
                    hashes.push((n, prefix));
                    Ok(())
                })
                .unwrap();
            let mut want = Vec::new();
            for n in 10..=last {
                let fork = u8::from(n >= fork_from);
                let held = (n % 7 != 6).then(|| rec(n, fork));
                assert_eq!(store.block(n).unwrap(), held, "block {n}");
                assert_eq!(store.block_hash(n).unwrap(), held.as_ref().map(|r| r.0));
                want.extend(held.map(|r| (n, u64::from_be_bytes(r.0[..8].try_into().unwrap()))));
                assert_eq!(
                    store.code(&code(n / 4).0).unwrap(),
                    Some(code(n / 4).1.to_vec())
                );
            }
            assert_eq!(hashes, want);
            assert_eq!(store.block(9).unwrap(), None);
            assert_eq!(store.block(last + 1).unwrap(), None);
            assert_eq!(store.code(&[1u8; 32]).unwrap(), None);
        };
        let store = Store::open(&dir, small_options()).unwrap();
        // Memtables of 16 blocks: several flushed, the last blocks not.
        for n in 10..=75 {
            write(&store, n, 0).unwrap();
            store.flush_if_due().unwrap();
        }
        check(&store, 75, u64::MAX);
        let durable = store.durable().unwrap();
        assert!(durable < 75 && durable >= 57, "flushed through {durable}");
        // The head block again: as the block it is, in the memtable or in
        // the files; another block in its place is refused.
        store.commit(&[], &[(75, rec(75, 0))], &[]).unwrap();
        assert!(store.commit(&[], &[(75, rec(75, 1))], &[]).is_err());
        assert_eq!(store.block(75).unwrap(), Some(rec(75, 0)));
        assert!(store.commit(&[], &[(74, rec(74, 0))], &[]).is_err());
        store
            .commit(&[], &[(durable, rec(durable, 0))], &[])
            .unwrap();
        assert!(store
            .commit(&[], &[(durable, rec(durable, 1))], &[])
            .is_err());
        drop(store);

        let store = Store::open(&dir, small_options()).unwrap();
        check(&store, durable, u64::MAX);
        // Another chain from there, flushed.
        for n in durable + 1..=120 {
            write(&store, n, 1).unwrap();
            store.flush_if_due().unwrap();
        }
        store.flush().unwrap();
        check(&store, 120, durable + 1);
        drop(store);
        let store = Store::open(&dir, small_options()).unwrap();
        check(&store, 120, durable + 1);
        // A rewind cuts the block files where the segments end.
        let landed = store.rewind(100).unwrap();
        assert!(landed <= 100 && landed > durable);
        check(&store, landed, durable + 1);
        drop(store);
        let store = Store::open(&dir, small_options()).unwrap();
        check(&store, landed, durable + 1);
        for n in landed + 1..=130 {
            write(&store, n, 1).unwrap();
        }
        store.flush().unwrap();
        check(&store, 130, durable + 1);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A reader does not wait for the writer: a block it can see (the head
    /// is at it, or its info is there) has its versions and its code.
    #[test]
    fn a_block_is_seen_with_all_it_wrote() {
        let dir = test_dir("commit-order");
        Store::create(&dir).unwrap();
        let store = Arc::new(Store::open(&dir, small_options()).unwrap());
        let account = |n: u64| -> ([u8; 32], Val) {
            let mut hash = [0xc0u8; 32];
            hash[..8].copy_from_slice(&n.to_be_bytes());
            let val = Val::Account {
                nonce: n,
                balance: [0; 32],
                code_hash: hash,
            };
            (address(n), val)
        };
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let (store, done) = (store.clone(), done.clone());
            std::thread::spawn(move || {
                let mut seen = 0u64;
                while !done.load(Ordering::Relaxed) {
                    let Some(head) = store.head() else { continue };
                    let via_info = (head + 1..head + 4)
                        .rev()
                        .find(|n| store.block(*n).unwrap().is_some());
                    for n in [Some(head), via_info].into_iter().flatten() {
                        let (address, val) = account(n);
                        let mut key = [0u8; 64];
                        key[..32].copy_from_slice(&address);
                        let read = store.get(false, &key[..32], n).unwrap();
                        assert_eq!(read.found, Some((n, val)), "block {n}");
                        let Val::Account { code_hash, .. } = val else {
                            unreachable!()
                        };
                        assert!(store.code(&code_hash).unwrap().is_some(), "code of {n}");
                        seen += 1;
                    }
                }
                seen
            })
        };
        // Batches of three blocks: each deploys an account, with its code,
        // and writes enough slots for a reader to get in between.
        let mut n = 1u64;
        while n <= 600 {
            let blocks: Vec<u64> = (n..n + 3).collect();
            let accounts: Vec<[([u8; 32], Val); 1]> =
                blocks.iter().map(|b| [account(*b)]).collect();
            let slots: Vec<Vec<([u8; 64], [u8; 32])>> = blocks
                .iter()
                .map(|b| {
                    (0..200)
                        .map(|s| (slot_key(1, b * 1000 + s), [*b as u8; 32]))
                        .collect()
                })
                .collect();
            let versions: Vec<BlockVersions> = blocks
                .iter()
                .enumerate()
                .map(|(i, b)| (*b, &accounts[i][..], &slots[i][..]))
                .collect();
            let infos: Vec<(u64, BlockRec)> = blocks
                .iter()
                .map(|b| {
                    let mut hash = [7u8; 32];
                    hash[..8].copy_from_slice(&b.to_be_bytes());
                    (*b, (hash, Arc::from(vec![1u8; 40])))
                })
                .collect();
            let codes: Vec<([u8; 32], Arc<[u8]>)> = blocks
                .iter()
                .map(|b| {
                    let Val::Account { code_hash, .. } = account(*b).1 else {
                        unreachable!()
                    };
                    (code_hash, Arc::from(vec![*b as u8; 100]))
                })
                .collect();
            store.commit(&versions, &infos, &codes).unwrap();
            store.flush_if_due().unwrap();
            n += 3;
        }
        done.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// While a base rewrite pass is under way, segments it will drop are
    /// not merged with later ones: the merged one would outlive the pass.
    #[test]
    fn segments_do_not_merge_across_the_block_a_pass_folds_up_to() {
        let dir = test_dir("merge-pass");
        Store::create(&dir).unwrap();
        let store = Store::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut r = Rng(0x5e9_0001);
        let mut head = 0;
        let mut segment = |store: &Store, model: &mut Model| {
            for _ in 0..5 {
                head += 1;
                apply_block(store, model, &mut r, head);
            }
            store.flush().unwrap();
            head
        };
        segment(&store, &mut model);
        let target = segment(&store, &mut model);
        store.inner.set_pass(1, target).unwrap();
        segment(&store, &mut model);
        segment(&store, &mut model);
        // Four storage segments, tiers of three: every three neighbours
        // have segments on both sides of the target.
        store.merge().unwrap();
        assert_eq!(store.inner.view.load().segs[1].len(), 4);
        let head = segment(&store, &mut model);
        store.merge().unwrap();
        let v = store.inner.view.load_full();
        assert_eq!(v.segs[1].len(), 3, "the three after the target merged");
        for s in &v.segs[1] {
            assert!(s.hi <= target || s.lo > target, "{}..={}", s.lo, s.hi);
        }
        check(&store, &model, head);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Time a throttle was not used gives no credit: what comes after it
    /// is paced like anything else.
    #[test]
    fn a_throttle_does_not_make_up_for_idle_time() {
        let dir = test_dir("throttle");
        Store::create(&dir).unwrap();
        let mut opts = small_options();
        opts.rewrite_bytes_per_sec = 1e6;
        let store = Store::open(&dir, opts).unwrap();
        let mut throttle = Throttle::new(&store.inner);
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        throttle.spend(600_000).unwrap();
        // 0.6 s at the rate, less the burst.
        assert!(started.elapsed() >= Duration::from_millis(350));
        // Merges and rewrites pay from one budget: what one spent, the
        // other waits for.
        let mut other = Throttle::new(&store.inner);
        let started = Instant::now();
        other.spend(300_000).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(250));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_load_gate_pauses_on_a_busy_second_and_resumes_after_a_quiet_spell() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut g = LoadGate::new(100.0, Duration::from_secs(3), t0, 0);
        assert!(!g.observe(at(500), 1000), "no sample within a second");
        assert!(!g.observe(at(1000), 50), "50/s");
        assert!(g.observe(at(2000), 200), "150/s");
        assert!(g.observe(at(3000), 210), "calm for 1 s");
        assert!(g.observe(at(4000), 220), "calm for 2 s");
        assert!(!g.observe(at(5000), 230), "calm for 3 s: resumed");
        assert!(g.observe(at(6000), 730), "busy again");
        assert!(g.observe(at(8000), 750), "calm for 2 s");
        assert!(
            g.observe(at(9000), 950),
            "a busy second starts the spell over"
        );
        assert!(g.observe(at(11000), 970), "calm for 2 s");
        assert!(!g.observe(at(12000), 980), "calm for 3 s");
        // A first sample after a long time without any averages over all of
        // it; the next sees the rate of the moment.
        let mut g = LoadGate::new(100.0, Duration::from_secs(3), t0, 0);
        assert!(!g.observe(at(3_600_000), 10_000));
        assert!(g.observe(at(3_601_000), 10_500));
        // A limit of 0: never.
        let mut off = LoadGate::new(0.0, Duration::ZERO, t0, 0);
        assert!(!off.observe(at(1000), 1 << 40));
    }

    #[test]
    fn the_jitter_raises_the_delta_size_and_lowers_the_filter_memory_that_start_a_rewrite() {
        // By size: from the factor-raised size on (the factor is in the
        // size measure), and overdue at twice it.
        assert!(!rewrite_due_at((0.99, 0.0), 1.2));
        assert!(rewrite_due_at((1.0, 0.0), 1.2));
        assert!(!rewrite_overdue((1.99, 0.0)));
        assert!(rewrite_overdue((2.0, 0.0)));
        // By filters: below their reserved memory by the factor, and
        // overdue at all of it, so they never take more than is reserved.
        assert!(!rewrite_due_at((0.0, 0.8), 1.2));
        assert!(rewrite_due_at((0.0, 0.84), 1.2));
        assert!(!rewrite_overdue((0.0, 0.99)));
        assert!(rewrite_overdue((0.0, 1.0)));
        assert!(rewrite_due_at((0.0, 1.0), 1.0));
    }

    #[test]
    fn rewrite_factors_spread_the_hosts_of_one_fleet() {
        assert_eq!(rewrite_factor(0.0, "archive-rpc-0"), 1.0);
        let f: Vec<f64> = (0..50)
            .map(|i| rewrite_factor(0.25, &format!("archive-rpc-{i}")))
            .collect();
        assert!(f.iter().all(|x| (1.0..1.25).contains(x)), "{f:?}");
        assert_eq!(f[3], rewrite_factor(0.25, "archive-rpc-3"));
        // Neighbouring names land apart: every fifth of the range is used.
        for fifth in 0..5 {
            let (lo, hi) = (1.0 + 0.05 * fifth as f64, 1.05 + 0.05 * fifth as f64);
            assert!(f.iter().any(|x| (lo..hi).contains(x)), "{f:?}");
        }
    }

    /// Merges and rewrites wait while lookups read many pages, until they
    /// calm down, the store closes, or the delta is overdue.
    #[test]
    fn background_io_waits_while_lookups_are_busy() {
        let dir = test_dir("gate");
        Store::create(&dir).unwrap();
        let mut opts = small_options();
        opts.pause_reads_per_sec = 100.0;
        opts.resume_after = Duration::from_millis(300);
        let store = Store::open(&dir, opts).unwrap();
        let inner = &store.inner;
        // Quiet: no wait.
        let started = Instant::now();
        Throttle::new(inner).spend(1).unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        // A busy second, then quiet: it waits for the next sample.
        std::thread::sleep(GATE_SAMPLE);
        inner.lookup_reads.fetch_add(1000, Ordering::Relaxed);
        let started = Instant::now();
        Throttle::new(inner).spend(1).unwrap();
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(900), "{waited:?}");
        // Lookups that stay busy hold it; an overdue delta lets it go on.
        let busy = AtomicBool::new(true);
        let (held, overdue_waited, resumed) = std::thread::scope(|s| {
            // Stops the lookups however the scope ends, so that a failed
            // check fails the test instead of hanging it.
            struct Stop<'a>(&'a AtomicBool);
            impl Drop for Stop<'_> {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Relaxed);
                }
            }
            let _stop = Stop(&busy);
            s.spawn(|| {
                while busy.load(Ordering::Relaxed) {
                    inner.lookup_reads.fetch_add(100, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            std::thread::sleep(GATE_SAMPLE);
            let waiter = s.spawn(|| Throttle::new(inner).spend(1));
            std::thread::sleep(Duration::from_millis(2500));
            let held = !waiter.is_finished();
            // No base and a few blocks: a delta far past the size that
            // starts a rewrite.
            let (mut model, mut r) = (Model::new(), Rng(7));
            for b in 1..=20 {
                apply_block(&store, &mut model, &mut r, b);
            }
            store.flush().unwrap();
            assert!(rewrite_overdue(inner.delta_load()));
            // The gate takes the delta's size once a second.
            let started = Instant::now();
            let overdue = s.spawn(move || {
                let r = Throttle::new(inner).spend(1);
                (r.is_ok(), started.elapsed())
            });
            // A wait that does not end is cut short by closing the store,
            // so that the test fails instead of hanging.
            while !(overdue.is_finished() && waiter.is_finished())
                && started.elapsed() < Duration::from_secs(5)
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            inner.stop.store(true, Ordering::SeqCst);
            let (overdue_ok, overdue_waited) = overdue.join().unwrap();
            assert!(overdue_ok, "an overdue delta goes on");
            let resumed = waiter.join().unwrap().is_ok();
            (held, overdue_waited, resumed)
        });
        assert!(held, "waits while lookups are busy");
        assert!(
            overdue_waited <= GATE_SAMPLE + Duration::from_millis(500),
            "{overdue_waited:?}"
        );
        assert!(resumed, "the one waiting goes on too");
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_store_that_closes_ends_a_wait_at_the_gate() {
        let dir = test_dir("gate-close");
        Store::create(&dir).unwrap();
        let mut opts = small_options();
        opts.pause_reads_per_sec = 100.0;
        opts.resume_after = Duration::from_secs(3600);
        let store = Store::open(&dir, opts).unwrap();
        let inner = &store.inner;
        std::thread::sleep(GATE_SAMPLE);
        inner.lookup_reads.fetch_add(1000, Ordering::Relaxed);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| Throttle::new(inner).spend(1));
            std::thread::sleep(Duration::from_millis(1500));
            assert!(!waiter.is_finished(), "waits for an hour of quiet");
            let started = Instant::now();
            inner.stop.store(true, Ordering::SeqCst);
            assert!(waiter.join().unwrap().is_err());
            assert!(started.elapsed() <= GATE_SAMPLE + Duration::from_millis(500));
        });
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn background_work_keeps_reads_right_under_writes() {
        let dir = test_dir("background");
        Store::create(&dir).unwrap();
        let mut opts = small_options();
        opts.background = true;
        opts.flush_blocks = 8;
        let store = Arc::new(Store::open(&dir, opts).unwrap());
        // The whole history up front, so that readers can check any height
        // already applied.
        let mut model = Model::new();
        let mut diffs = Vec::new();
        let mut r = Rng(99);
        for block in 1..=400u64 {
            let (accounts, slots) = block_diff(&mut r, block);
            for (a, v) in &accounts {
                let mut k = [0u8; 64];
                k[..32].copy_from_slice(a);
                model.insert((false, k, block), *v);
            }
            for (k, v) in &slots {
                model.insert((true, *k, block), Val::Storage(*v));
            }
            diffs.push((accounts, slots));
        }
        let model = Arc::new(model);
        let applied = Arc::new(AtomicU64::new(0));
        let keys: Arc<Vec<(bool, [u8; 64])>> = Arc::new({
            let mut k: Vec<_> = model.keys().map(|k| (k.0, k.1)).collect();
            k.dedup();
            k
        });
        let readers: Vec<_> = (0..4u64)
            .map(|t| {
                let (store, model, applied, keys) =
                    (store.clone(), model.clone(), applied.clone(), keys.clone());
                std::thread::spawn(move || {
                    let mut r = Rng(1000 + t);
                    let mut n = 0u64;
                    while applied.load(Ordering::Acquire) < 400 || n < 20_000 {
                        let head = applied.load(Ordering::Acquire);
                        if head == 0 {
                            std::thread::yield_now();
                            continue;
                        }
                        let (storage, key) = keys[r.below(keys.len() as u64) as usize];
                        let h = 1 + r.below(head);
                        let want = model
                            .range((storage, key, 0)..=(storage, key, h))
                            .next_back()
                            .map(|(kb, v)| (kb.2, *v));
                        // The real next version, among those applied when
                        // the read began.
                        let next = if h >= head {
                            u64::MAX
                        } else {
                            model
                                .range((storage, key, h + 1)..=(storage, key, head))
                                .next()
                                .map_or(u64::MAX, |(kb, _)| kb.2)
                        };
                        let got = store.get(storage, &key[..key_len(storage)], h).unwrap();
                        assert_eq!(got.found, want);
                        assert!(
                            got.next > h && got.next <= next,
                            "read at {h} with head {head}: next {} but the key's next version is at {next}",
                            got.next
                        );
                        n += 1;
                    }
                    n
                })
            })
            .collect();
        for (i, (accounts, slots)) in diffs.iter().enumerate() {
            let block = i as u64 + 1;
            store.apply(block, accounts, slots).unwrap();
            store.flush_if_due().unwrap();
            applied.store(block, Ordering::Release);
            if block % 100 == 0 {
                // The rewriter runs on its own timer; make it work now.
                store.rewrite_base().unwrap();
            }
        }
        for t in readers {
            assert!(t.join().unwrap() >= 20_000);
        }
        store.flush().unwrap();
        check(&store, &model, 400);
        assert!(store.durable() == Some(400) || store.durable() == Some(399));
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn open_removes_leftovers_and_reports_damage() {
        let dir = test_dir("damage");
        Store::create(&dir).unwrap();
        let store = Store::open(&dir, small_options()).unwrap();
        let mut model = Model::new();
        let mut r = Rng(5);
        for block in 1..=64 {
            apply_block(&store, &mut model, &mut r, block);
        }
        store.flush().unwrap();
        drop(store);
        // What an interrupted flush leaves behind, and an address filter of
        // an earlier build with its line in the manifest.
        for name in [
            "seg-00009999-s.v4",
            "seg-00009999-s.cidx",
            "MANIFEST.tmp",
            "dict-000777.dict",
            "flt-00000001-0123456789abcdef01234567.bloom",
        ] {
            std::fs::write(dir.join(name), b"partial").unwrap();
        }
        let manifest = std::fs::read_to_string(dir.join(MANIFEST)).unwrap();
        let line = format!(
            "filter 1 {} 5 flt-00000001-0123456789abcdef01234567\n",
            "01".repeat(32)
        );
        std::fs::write(dir.join(MANIFEST), manifest + &line).unwrap();
        std::fs::write(dir.join("unrelated"), b"kept").unwrap();
        let store = Store::open(&dir, small_options()).unwrap();
        assert!(!dir.join("seg-00009999-s.v4").exists());
        assert!(!dir.join("dict-000777.dict").exists());
        assert!(!dir
            .join("flt-00000001-0123456789abcdef01234567.bloom")
            .exists());
        assert!(dir.join("unrelated").exists());
        check(&store, &model, 64);
        let seg = store.inner.view.load().segs[1][0].name.clone();
        drop(store);

        // A flipped bit in a page is an error, not a wrong answer.
        let path = file::data_path(&dir.join(&seg));
        let mut bytes = std::fs::read(&path).unwrap();
        let at = bytes.len() / 2;
        bytes[at] ^= 0x10;
        std::fs::write(&path, &bytes).unwrap();
        let store = Store::open(&dir, small_options()).unwrap();
        let mut errors = 0;
        for (storage, key, _) in model.keys().filter(|k| k.0) {
            match store.get(*storage, key, 64) {
                Ok(read) => {
                    let want = model
                        .range((true, *key, 0)..=(true, *key, 64))
                        .next_back()
                        .map(|(kb, v)| (kb.2, *v));
                    assert_eq!(read.found, want);
                }
                Err(_) => errors += 1,
            }
        }
        assert!(errors > 0, "the damaged page was read");
        drop(store);

        // A truncated file fails the open.
        std::fs::write(&path, &bytes[..bytes.len() - 64]).unwrap();
        assert!(Store::open(&dir, small_options()).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn base_first_fast_path_preserves_found_and_next_across_delta_layers() {
        let dir = test_dir("base-first");
        Store::create(&dir).unwrap();
        let store = Store::open(&dir, small_options()).unwrap();

        let k_base_only = slot_key(1, 1);
        let k_in_seg1 = slot_key(1, 2);
        let k_in_seg2 = slot_key(1, 3);
        let k_in_frozen = slot_key(1, 4);
        let k_in_active = slot_key(1, 5);
        let k_absent = slot_key(1, 99);
        let val = |v: u8| [v; 32];

        // Base history (blocks 1..=20): every key except k_absent gets a version at 5,
        // and k_base_only also gets a newer version at 15 inside the base.
        store
            .apply(
                5,
                &[],
                &[
                    (k_base_only, val(1)),
                    (k_in_seg1, val(2)),
                    (k_in_seg2, val(3)),
                    (k_in_frozen, val(4)),
                    (k_in_active, val(5)),
                ],
            )
            .unwrap();
        store.apply(15, &[], &[(k_base_only, val(11))]).unwrap();
        store.apply(20, &[], &[]).unwrap();
        store.flush().unwrap();
        store.rewrite_base().unwrap();

        // Delta segment 1 (blocks 21..=30): updates k_in_seg1 at 25.
        store.apply(21, &[], &[]).unwrap();
        store.apply(25, &[], &[(k_in_seg1, val(22))]).unwrap();
        store.apply(30, &[], &[]).unwrap();
        store.flush().unwrap();

        // Delta segment 2 (blocks 31..=40): updates k_in_seg2 at 35 (and k_in_seg1 again at 38).
        store.apply(31, &[], &[]).unwrap();
        store.apply(35, &[], &[(k_in_seg2, val(33))]).unwrap();
        store.apply(38, &[], &[(k_in_seg1, val(29))]).unwrap();
        store.apply(40, &[], &[]).unwrap();
        store.flush().unwrap();

        // Frozen memtable (blocks 41..=50): updates k_in_frozen at 45.
        store.apply(41, &[], &[]).unwrap();
        store.apply(45, &[], &[(k_in_frozen, val(44))]).unwrap();
        store.apply(50, &[], &[]).unwrap();
        assert!(store.inner.freeze());

        // Active memtable (blocks 51..=60): updates k_in_active at 55.
        store.apply(51, &[], &[]).unwrap();
        store.apply(55, &[], &[(k_in_active, val(55))]).unwrap();
        store.apply(60, &[], &[]).unwrap();

        // Read at h = 10 (<= base.hi = 20 and < delta_lo = 21): hits base-first fast path.
        // 1) k_base_only has next = 15 <= delta_lo (21): returns immediately from base.
        let r = store.get(true, &k_base_only, 10).unwrap();
        assert_eq!(r.found, Some((5, Val::Storage(val(1)))));
        assert_eq!(r.next, 15);

        // 2) k_in_seg1 has no newer version in base; oldest delta seg (lo=21) bloom matches.
        let r = store.get(true, &k_in_seg1, 10).unwrap();
        assert_eq!(r.found, Some((5, Val::Storage(val(2)))));
        assert_eq!(r.next, 21);

        // 3) k_in_seg2 is only in seg 2 (lo=31); next <= 31 (bloom FP on seg 1 could lower it to 21, never > 31).
        let r = store.get(true, &k_in_seg2, 10).unwrap();
        assert_eq!(r.found, Some((5, Val::Storage(val(3)))));
        assert!(r.next > 10 && r.next <= 31, "next={}", r.next);

        // 4) k_in_frozen is only in frozen memtable (version at 45).
        let r = store.get(true, &k_in_frozen, 10).unwrap();
        assert_eq!(r.found, Some((5, Val::Storage(val(4)))));
        assert!(r.next > 10 && r.next <= 45, "next={}", r.next);

        // 5) k_in_active is only in active memtable (version at 55).
        let r = store.get(true, &k_in_active, 10).unwrap();
        assert_eq!(r.found, Some((5, Val::Storage(val(5)))));
        assert!(r.next > 10 && r.next <= 55, "next={}", r.next);

        // 6) k_absent is absent across all layers; check file_get read accounting directly too.
        let r = store.get(true, &k_absent, 10).unwrap();
        assert_eq!(r.found, None);
        assert!(r.next > 10);

        // Read at h = 20 (boundary == base.hi, still < delta_lo = 21) for k_base_only.
        let r = store.get(true, &k_base_only, 20).unwrap();
        assert_eq!(r.found, Some((15, Val::Storage(val(11)))));
        assert!(r.next > 20);

        // Read in delta range (h = 25, 45, 55) uses normal path and finds newer versions.
        assert_eq!(
            store.get(true, &k_in_seg1, 25).unwrap().found,
            Some((25, Val::Storage(val(22))))
        );
        assert_eq!(
            store.get(true, &k_in_frozen, 45).unwrap().found,
            Some((45, Val::Storage(val(44))))
        );
        assert_eq!(
            store.get(true, &k_in_active, 55).unwrap().found,
            Some((55, Val::Storage(val(55))))
        );

        // Verify file_get page read counting on a cold cache miss vs warm cache hit.
        // Re-open with fresh empty page cache so the first file_get reads from file.
        drop(store);
        let fresh_key = slot_key(1, 200);
        let store = Store::open(&dir, small_options()).unwrap();
        let v = store.inner.view.load();
        let base_file = &v.base[1][0].file;
        let mut reads = 0u64;
        let (found, _) = store
            .inner
            .file_get(base_file, &fresh_key, 10, &mut reads)
            .unwrap();
        assert!(found.is_none());
        assert_eq!(reads, 1, "cold absent lookup reads 1 page");
        let mut reads_warm = 0u64;
        let (found, _) = store
            .inner
            .file_get(base_file, &fresh_key, 10, &mut reads_warm)
            .unwrap();
        assert!(found.is_none());
        assert_eq!(reads_warm, 0, "warm cache hit reads 0 pages");
        drop(v);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn get_many_matches_scalar_get_across_cold_parallel_and_all_layers() {
        let dir = test_dir("get-many");
        Store::create(&dir).unwrap();
        let mut opts = small_options();
        opts.base_file_bytes = 24 << 10; // Force multiple base files and many pages
        let store = Store::open(&dir, opts.clone()).unwrap();

        let mut r = Rng(0x7788_99aa_bbcc_ddee);
        let mut all_slots: Vec<[u8; 64]> = Vec::new();
        let mut all_accts: Vec<[u8; 32]> = Vec::new();
        for a in 0..24u64 {
            let mut ak = [0u8; 32];
            ak[..8].copy_from_slice(&(a.wrapping_mul(0x9e37_79b9_7f4a_7c15)).to_be_bytes());
            // Include 10-byte prefix collision pair.
            if a == 22 || a == 23 {
                ak[..10].fill(0x5a);
                ak[31] = a as u8;
            }
            all_accts.push(ak);
            for s in 0..30u64 {
                let mut sk = [0u8; 64];
                sk[..32].copy_from_slice(&ak);
                sk[32..40].copy_from_slice(&(s.wrapping_mul(0xbf58_476d_1ce4_e5b9)).to_be_bytes());
                all_slots.push(sk);
            }
        }

        // Blocks 1..=20 -> base files (multiple base files & >16 pages).
        for block in 1..=20u64 {
            let mut accts = std::collections::BTreeMap::new();
            let mut slots = std::collections::BTreeMap::new();
            for (i, ak) in all_accts.iter().enumerate() {
                if (i as u64 + block).is_multiple_of(3) {
                    let val = if block == 12 && i.is_multiple_of(7) {
                        Val::Deleted
                    } else {
                        let mut bal = [0u8; 32];
                        bal[24..].copy_from_slice(&(block * 100 + i as u64).to_be_bytes());
                        Val::Account {
                            nonce: block,
                            balance: bal,
                            code_hash: codec::KECCAK_EMPTY,
                        }
                    };
                    accts.insert(*ak, val);
                }
            }
            for _ in 0..90 {
                let sk = all_slots[r.below(all_slots.len() as u64) as usize];
                let mut v = [0u8; 32];
                v[24..].copy_from_slice(&r.next().to_be_bytes());
                slots.insert(sk, v);
            }
            let accts: Vec<_> = accts.into_iter().collect();
            let slots: Vec<_> = slots.into_iter().collect();
            store.apply(block, &accts, &slots).unwrap();
        }
        store.flush().unwrap();
        store.rewrite_base().unwrap();

        // Blocks 21..=25 -> delta segment 1; 26..=30 -> delta segment 2.
        for (start, end) in [(21u64, 25u64), (26, 30)] {
            for block in start..=end {
                let sk = all_slots[(block as usize * 13) % all_slots.len()];
                let mut v = [0u8; 32];
                v[31] = block as u8;
                store.apply(block, &[], &[(sk, v)]).unwrap();
            }
            store.flush().unwrap();
        }
        drop(store);

        // Reopen cold so PageCache is empty and >=4 uncached pages trigger PageReadPool!
        let store = Store::open(&dir, opts).unwrap();
        // Add frozen memtable (31..=33) and active memtable (34..=36).
        for block in 31..=33u64 {
            let sk = all_slots[(block as usize * 7) % all_slots.len()];
            store.apply(block, &[], &[(sk, [block as u8; 32])]).unwrap();
        }
        assert!(store.inner.freeze());
        for block in 34..=36u64 {
            let sk = all_slots[(block as usize * 11) % all_slots.len()];
            store.apply(block, &[], &[(sk, [block as u8; 32])]).unwrap();
        }

        // Build deliberately unsorted batch with duplicates, boundary keys, and misses.
        let mut slot_queries: Vec<[u8; 64]> = vec![[0u8; 64], [0xffu8; 64]];
        for idx in (0..all_slots.len()).step_by(5) {
            slot_queries.push(all_slots[idx]);
            if idx.is_multiple_of(15) {
                slot_queries.push(all_slots[idx]); // duplicate
                let mut absent = all_slots[idx];
                absent[63] ^= 0x55;
                slot_queries.push(absent);
            }
        }
        slot_queries.reverse();
        let slot_refs: Vec<&[u8]> = slot_queries.iter().map(|k| k.as_slice()).collect();

        // Pass 0 exercises cold uncached parallel fetch; pass 1 exercises warm PageCache.
        for _pass in 0..2 {
            for h in [1u64, 10, 20, 23, 28, 32, 35, 100] {
                let batched = store.get_many(true, &slot_refs, h).unwrap();
                assert_eq!(batched.len(), slot_refs.len());
                for (k, got) in slot_refs.iter().zip(batched) {
                    let want = store.get(true, k, h).unwrap();
                    assert_eq!(got, want, "slot mismatch at h={h}");
                }
            }
        }

        let mut acct_queries: Vec<[u8; 32]> = vec![[0u8; 32], [0xffu8; 32]];
        acct_queries.extend_from_slice(&all_accts);
        acct_queries.extend_from_slice(&all_accts[..6]); // duplicates
        acct_queries.reverse();
        let acct_refs: Vec<&[u8]> = acct_queries.iter().map(|k| k.as_slice()).collect();
        for h in [1u64, 12, 20, 35] {
            let batched = store.get_many(false, &acct_refs, h).unwrap();
            for (k, got) in acct_refs.iter().zip(batched) {
                let want = store.get(false, k, h).unwrap();
                assert_eq!(got, want, "acct mismatch at h={h}");
            }
        }
        assert!(store.get_many(true, &[], 10).unwrap().is_empty());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn page_cache_snapshot_roundtrip_and_resilience() {
        let root = test_dir("hot-pages");
        let store_dir = root.join("v4");
        let snap_path = root.join(super::super::HOT_PAGES_FILE);
        Store::create(&store_dir).unwrap();

        let mut base_opts = small_options();
        base_opts.base_file_bytes = 32 << 10;
        let store = Store::open(&store_dir, base_opts.clone()).unwrap();
        let mut r = Rng(0x51a9_5001);
        let accts: Vec<[u8; 32]> = (0..64).map(address).collect();
        let slots: Vec<[u8; 64]> = (0..1_000).map(|i| slot_key(i / 20, i % 20)).collect();
        for block in 1..=24u64 {
            let mut ba = BTreeMap::new();
            let mut bs = BTreeMap::new();
            for (i, ak) in accts.iter().enumerate() {
                if (i as u64 + block).is_multiple_of(3) {
                    let mut bal = [0u8; 32];
                    bal[24..].copy_from_slice(&(block * 1000 + i as u64).to_be_bytes());
                    ba.insert(
                        *ak,
                        Val::Account {
                            nonce: block,
                            balance: bal,
                            code_hash: codec::KECCAK_EMPTY,
                        },
                    );
                }
            }
            for _ in 0..200 {
                let sk = slots[r.below(slots.len() as u64) as usize];
                let mut v = [0u8; 32];
                v[24..].copy_from_slice(&r.next().to_be_bytes());
                bs.insert(sk, v);
            }
            let ba: Vec<_> = ba.into_iter().collect();
            let bs: Vec<_> = bs.into_iter().collect();
            store.apply(block, &ba, &bs).unwrap();
        }
        store.flush().unwrap();
        store.rewrite_base().unwrap();
        for block in 25..=30u64 {
            let sk = slots[(block as usize * 11) % slots.len()];
            store.apply(block, &[], &[(sk, [block as u8; 32])]).unwrap();
        }
        store.flush().unwrap();
        drop(store);

        // 1. Cold open populates cache on read and persists snapshot on drop.
        let mut snap_opts = base_opts.clone();
        snap_opts.page_cache_snapshot_path = Some(snap_path.clone());
        let store = Store::open(&store_dir, snap_opts.clone()).unwrap();
        let slot_refs: Vec<&[u8]> = slots.iter().map(|k| k.as_slice()).collect();
        let acct_refs: Vec<&[u8]> = accts.iter().map(|k| k.as_slice()).collect();
        let expected_slots = store.get_many(true, &slot_refs, 28).unwrap();
        let expected_accts = store.get_many(false, &acct_refs, 28).unwrap();
        assert!(store.inner.lookup_reads.load(Ordering::Relaxed) > 0);
        let cached_before = store.inner.cache.len();
        assert!(cached_before >= 8);
        drop(store);
        let saved_bytes = std::fs::read(&snap_path).unwrap();

        // 2. Warm reopen cleans stale `.tmp`, preloads all pages, and serves with 0 device reads.
        let stale_tmp = snapshot_tmp_path(&snap_path);
        std::fs::write(&stale_tmp, b"partial").unwrap();
        let store = Store::open(&store_dir, snap_opts.clone()).unwrap();
        assert!(!stale_tmp.exists());
        assert_eq!(store.inner.cache.len(), cached_before);
        assert_eq!(store.inner.lookup_reads.load(Ordering::Relaxed), 0);
        assert_eq!(
            store.get_many(true, &slot_refs, 28).unwrap(),
            expected_slots
        );
        assert_eq!(
            store.get_many(false, &acct_refs, 28).unwrap(),
            expected_accts
        );
        assert_eq!(store.inner.lookup_reads.load(Ordering::Relaxed), 0);
        drop(store);

        // 3. Maintenance open neither warms nor overwrites the snapshot; low-watermark cache preserves it.
        let maint = Store::open(&store_dir, Options::maintenance(64 << 20)).unwrap();
        assert_eq!(maint.inner.cache.len(), 0);
        drop(maint);
        assert_eq!(std::fs::read(&snap_path).unwrap(), saved_bytes);

        let _ = std::fs::remove_file(&snap_path);
        let low_store = Store::open(&store_dir, snap_opts.clone()).unwrap();
        std::fs::write(&snap_path, &saved_bytes).unwrap();
        let _ = low_store.get(true, &slots[0], 20).unwrap();
        drop(low_store);
        assert_eq!(std::fs::read(&snap_path).unwrap(), saved_bytes);

        // 4. Retired fids after base rewrite and corrupt/bad-CRC files never fail `Store::open`.
        let rw = Store::open(&store_dir, base_opts).unwrap();
        rw.rewrite_base().unwrap();
        drop(rw);
        let after_rw = Store::open(&store_dir, snap_opts.clone()).unwrap();
        assert_eq!(
            after_rw.get_many(true, &slot_refs, 28).unwrap(),
            expected_slots
        );
        drop(after_rw);

        let mut bad_crc = saved_bytes;
        *bad_crc.last_mut().unwrap() ^= 0xff;
        std::fs::write(&snap_path, &bad_crc).unwrap();
        let cold_again = Store::open(&store_dir, snap_opts).unwrap();
        assert_eq!(cold_again.inner.cache.len(), 0);
        let _ = cold_again.get(true, &slots[0], 20).unwrap();
        drop(cold_again);
        assert!(decode_hot_pages(&std::fs::read(&snap_path).unwrap()).is_ok());

        // 5. Uniform downsampling and malformed header overflow bounds.
        let mut lists = vec![vec![0u32, 1, 2, 3, 4, 5], vec![10, 11, 12, 13, 14, 15]];
        assert_eq!(downsample_page_lists(&mut lists, 12, 5, |v| v), 7);
        assert_eq!(lists.iter().map(Vec::len).sum::<usize>(), 5);

        let mut craft = Vec::new();
        craft.extend_from_slice(HOT_PAGES_MAGIC);
        craft.extend_from_slice(&HOT_PAGES_VERSION.to_le_bytes());
        craft.extend_from_slice(&1u32.to_le_bytes());
        craft.extend_from_slice(&1u64.to_le_bytes());
        craft.extend_from_slice(&0u64.to_le_bytes());
        craft.extend_from_slice(&1u32.to_le_bytes());
        craft.extend_from_slice(&0u32.to_le_bytes());
        craft.extend_from_slice(&128u64.to_le_bytes());
        craft.extend_from_slice(&0u32.to_le_bytes());
        craft.extend_from_slice(&0x3fff_ffffu32.to_le_bytes());
        let crc = crc32fast::hash(&craft);
        craft.extend_from_slice(&crc.to_le_bytes());
        assert!(decode_hot_pages(&craft).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn max_page_cache_cap_and_mapped_segment_blooms() {
        let dir = test_dir("page-cache-cap-and-bloom");
        Store::create(&dir).unwrap();

        let mut opts = small_options();
        opts.budget_bytes = 512 << 20;
        opts.block_cache_bytes = 1 << 20;

        // 1) Nonzero cap limits cache_capacity_bytes below the residual.
        let mut capped_opts = opts.clone();
        capped_opts.max_page_cache_bytes = 96 << 20;
        let store = Store::open(&dir, capped_opts).unwrap();
        assert_eq!(store.inner.cache_capacity_bytes, 96 << 20);

        // Apply records and flush: newly published segments must have mmap-backed blooms.
        store
            .apply(
                1,
                &[(
                    address(1),
                    Val::Account {
                        nonce: 1,
                        balance: [0; 32],
                        code_hash: codec::KECCAK_EMPTY,
                    },
                )],
                &[(slot_key(1, 1), [7; 32])],
            )
            .unwrap();
        store.flush().unwrap();
        {
            let view = store.inner.view.load();
            let seg_count = view.segs.iter().flatten().count();
            assert_eq!(seg_count, 2);
            assert!(view.segs.iter().flatten().all(|s| s.bloom.is_mapped()));
        }
        drop(store);

        // 2) Small nonzero cap still respects the 64 MiB floor.
        let mut floor_opts = opts.clone();
        floor_opts.max_page_cache_bytes = 16 << 20;
        let store_floor = Store::open(&dir, floor_opts).unwrap();
        assert_eq!(store_floor.inner.cache_capacity_bytes, 64 << 20);
        drop(store_floor);

        // 3) Zero cap disables the limit and leaves the full residual; reopened segments stay mapped.
        let mut uncapped_opts = opts;
        uncapped_opts.max_page_cache_bytes = 0;
        let store_uncapped = Store::open(&dir, uncapped_opts).unwrap();
        assert!(store_uncapped.inner.cache_capacity_bytes > 256 << 20);
        assert!(store_uncapped
            .inner
            .view
            .load()
            .segs
            .iter()
            .flatten()
            .all(|s| s.bloom.is_mapped()));
        drop(store_uncapped);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod weight_tests {
    use super::*;

    #[test]
    fn a_page_weighs_its_allocation() {
        let weigh = |len: usize| PageWeighter.weight(&0, &Arc::from(vec![0u8; len])) - 96;
        // jemalloc's classes around a page: 10K, 12K, 14K, 16K, 20K.
        assert_eq!(weigh(12_000), 12_288);
        assert_eq!(weigh(12_288 - 16), 12_288);
        assert_eq!(weigh(12_288), 14_336);
        assert_eq!(weigh(16_000), 16_384);
        assert_eq!(weigh(17_000), 20_480);
        assert_eq!(weigh(10), 64);
    }

    #[test]
    fn closed_pages_fit_target_jemalloc_size_class() {
        let dir = super::tests::test_dir("page-headroom");
        std::fs::create_dir_all(&dir).unwrap();
        let dict = Arc::new(Dict::new(0, Vec::new()));

        for storage in [false, true] {
            let base = dir.join(if storage { "s" } else { "a" });
            let mut writer = PageWriter::new(&base, storage, &dict, 1, None).unwrap();
            let klen = key_len(storage);
            for i in 0..1_200u64 {
                let mut key = [0u8; 64];
                key[..8].copy_from_slice(&i.to_be_bytes());
                key[klen - 8..klen]
                    .copy_from_slice(&(i.wrapping_mul(0x9e3779b97f4a7c15)).to_be_bytes());
                let mut word = [0u8; 32];
                word[24..].copy_from_slice(&(i + 1).to_be_bytes());
                let val = if storage {
                    Val::Storage(word)
                } else {
                    Val::Account {
                        nonce: i,
                        balance: word,
                        code_hash: [0xab; 32],
                    }
                };
                writer.add(&key[..klen], (i % 100) + 1, &val).unwrap();
            }
            writer.finish().unwrap();
            let pf = PageFile::open(&base, 1, storage, dict.clone()).unwrap();
            assert!(pf.index.pages() >= 3, "expected multiple full pages");
            // Check every closed page (all pages before the final partial tail).
            for c in 0..pf.index.pages() - 1 {
                let raw = pf.read_page(c).unwrap();
                let alloc_bin = PageWeighter.weight(&0, &raw) - 96;
                assert!(
                    alloc_bin <= 12_288,
                    "storage={storage} page {c} raw len {} spilled into {alloc_bin} B jemalloc bin",
                    raw.len()
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Not a test: prints the cost of lookups on a small store whose pages are
/// all cached. `cargo test --release -p leafage-evm-storage --lib
/// lookup_cost -- --ignored --nocapture`.
#[cfg(test)]
mod lookup_cost {
    use super::tests::{slot_key, small_options, test_dir, Rng};
    use super::*;

    #[test]
    #[ignore]
    fn lookup_cost() {
        let dir = test_dir("cost");
        Store::create(&dir).unwrap();
        let mut opts = Options::maintenance(4 << 30);
        opts.flush_blocks = 2000;
        opts.base_file_bytes = 64 << 20;
        let store = Store::open(&dir, opts).unwrap();
        let mut r = Rng(0xfeed_beef_1234_5677);
        // 2000 contracts of 500 slots and one of a million, four million versions.
        let key = |r: &mut Rng| {
            if r.below(4) == 0 {
                slot_key(0, r.below(1_000_000))
            } else {
                slot_key(1 + r.below(2000), r.below(500))
            }
        };
        for block in 1..=8000u64 {
            let mut slots: std::collections::BTreeMap<[u8; 64], [u8; 32]> = Default::default();
            for _ in 0..500 {
                let mut v = [0u8; 32];
                v[24..].copy_from_slice(&r.next().to_be_bytes());
                slots.insert(key(&mut r), v);
            }
            let slots: Vec<_> = slots.into_iter().collect();
            store.apply(block, &[], &slots).unwrap();
            store.flush_if_due().unwrap();
        }
        store.flush().unwrap();
        store.rewrite_base().unwrap();
        let (files, bytes, ..) = store.sizes();
        println!(
            "{files} base files, {:.1} MiB",
            bytes as f64 / (1 << 20) as f64
        );
        let probes: Vec<([u8; 64], u64)> = (0..2_000_000)
            .map(|i| {
                let mut k = key(&mut r);
                if i % 5 == 0 {
                    k[63] ^= 1; // absent
                }
                (k, 1 + r.below(8000))
            })
            .collect();
        for pass in 0..3 {
            for threads in [1usize, 8] {
                let t = Instant::now();
                let found: u64 = std::thread::scope(|scope| {
                    let workers: Vec<_> = (0..threads)
                        .map(|w| {
                            let (store, probes) = (&store, &probes);
                            scope.spawn(move || {
                                let mut found = 0u64;
                                for (k, h) in probes.iter().skip(w).step_by(threads) {
                                    found += store.get(true, k, *h).unwrap().found.is_some() as u64;
                                }
                                found
                            })
                        })
                        .collect();
                    workers.into_iter().map(|w| w.join().unwrap()).sum()
                });
                let secs = t.elapsed().as_secs_f64();
                println!(
                    "pass {pass}, {threads} threads: {:.2} us/get of one thread, {:.0} gets/s, {found} found",
                    secs * 1e6 * threads as f64 / probes.len() as f64,
                    probes.len() as f64 / secs
                );
            }
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scan_recent_hot_keys_and_warmup_snapshot_protection() {
        use leafage_evm_types::H256;

        let dir = test_dir("scan-recent-hot-keys");
        Store::create(&dir).unwrap();
        let snap_path = dir.join("LEAFAGE_V4_HOT_PAGES");
        let mut opts = small_options();
        opts.page_cache_snapshot_path = Some(snap_path.clone());
        let store = Store::open(&dir, opts.clone()).unwrap();
        assert!(!store.page_cache_restore_report().snapshot_present);

        let contract_a = [0x11u8; 32];
        let contract_b = [0x22u8; 32];
        let eoa = [0x33u8; 32];
        let code_hash = [0xaau8; 32];

        let mk_slot = |addr: [u8; 32], slot_byte: u8| -> [u8; 64] {
            let mut k = [0u8; 64];
            k[..32].copy_from_slice(&addr);
            k[32..64].fill(slot_byte);
            k
        };

        // Block 1..=3: contract_a touches 2 slots in the same block (distinct-block
        // count for contract_a across blocks 1..=3 must be 3, not 6).
        for blk in 1..=3u64 {
            store
                .apply(
                    blk,
                    &[
                        (
                            contract_a,
                            Val::Account {
                                nonce: 1,
                                balance: [0; 32],
                                code_hash,
                            },
                        ),
                        (
                            eoa,
                            Val::Account {
                                nonce: blk,
                                balance: [1; 32],
                                code_hash: codec::KECCAK_EMPTY,
                            },
                        ),
                    ],
                    &[
                        (mk_slot(contract_a, 1), [blk as u8; 32]),
                        (mk_slot(contract_a, 2), [blk as u8; 32]),
                    ],
                )
                .unwrap();
        }
        // Block 4: contract_b deployed with code (no storage touch yet).
        store
            .apply(
                4,
                &[(
                    contract_b,
                    Val::Account {
                        nonce: 1,
                        balance: [0; 32],
                        code_hash,
                    },
                )],
                &[],
            )
            .unwrap();
        store.flush().unwrap();

        let cancel = AtomicBool::new(false);
        let hot = store.scan_recent_hot_keys(10, 8 << 20, 16, 16, &cancel);
        assert!(hot.scanned_segments >= 2);
        assert!(hot.accounts.iter().any(|(k, _)| *k == H256::from(contract_a)));
        assert!(hot.accounts.iter().any(|(k, _)| *k == H256::from(contract_b)));
        // EOAs (KECCAK_EMPTY) without storage must never be added from account segments.
        assert!(!hot.accounts.iter().any(|(k, _)| *k == H256::from(eoa)));
        assert_eq!(hot.slots.len(), 2);

        // Cancellation stops scanning immediately.
        let cancelled = AtomicBool::new(true);
        let empty = store.scan_recent_hot_keys(10, 8 << 20, 16, 16, &cancelled);
        assert_eq!(empty.scanned_pages, 0);

        // Warm both pages into the page cache and save a full snapshot (2 pages: 1 acct + 1 storage).
        let _ = store.get(false, &contract_a, 4).unwrap();
        let _ = store.get(true, &mk_slot(contract_a, 1), 4).unwrap();
        store.save_page_cache_snapshot_with_reason("warmup");
        assert!(snap_path.exists());
        let full_snap = std::fs::read(&snap_path).unwrap();
        drop(store);

        // Reopen without auto-warming by clearing snapshot temporarily, then restore
        // the 2-page snapshot on disk while cache holds only 1 page: `"warmup"` MUST NOT
        // overwrite the larger 2-page snapshot on disk.
        std::fs::remove_file(&snap_path).unwrap();
        let store2 = Store::open(&dir, opts.clone()).unwrap();
        std::fs::write(&snap_path, &full_snap).unwrap();
        let _ = store2.get(false, &contract_a, 4).unwrap(); // only 1 page in cache
        store2.save_page_cache_snapshot_with_reason("warmup");
        assert_eq!(std::fs::read(&snap_path).unwrap(), full_snap);

        // Reopen with the 2-page snapshot intact and verify `PageCacheRestoreReport`.
        drop(store2);
        std::fs::write(&snap_path, &full_snap).unwrap();
        let store3 = Store::open(&dir, opts).unwrap();
        let rep = store3.page_cache_restore_report();
        assert!(rep.snapshot_present);
        assert_eq!(rep.warmed_pages, 2);
        assert_eq!(rep.failed_spans, 0);
        drop(store3);
        let _ = std::fs::remove_dir_all(dir);
    }
}
