//! Page files of archive schema v4: `<name>.v4` (pages) with `<name>.cidx`
//! (the index, see [`super::index`]) and, for delta segments, `<name>.bloom`.
//!
//! The data file is a sequence of stored pages, each
//! `clen u32 LE | zstd frame | zero padding` up to a multiple of 64 bytes.
//! Frames are compressed with the file's dictionary and carry zstd's
//! content checksum. Files are written once and never modified.

use super::super::mmap::Mmap;
use super::codec::{self, key_len, page_target, rd32, rd64, PageEnc, Val};
use super::index::{Index, IndexBuilder, UNIT};
use super::{corrupt, io_stats};
use crate::db_impl::error::Error;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::collections::BinaryHeap;
use std::fs::File;
#[cfg(target_os = "linux")]
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use zstd::zstd_safe;

/// Alignment of direct reads.
const ALIGN: usize = 4096;
/// Largest raw page accepted: far above what the encoder produces.
const MAX_RAW_PAGE: usize = 4 << 20;
/// Sequential read window.
const SEQ_WINDOW: usize = 4 << 20;
/// A writer hands its dirty pages to the device and drops them from the
/// page cache this often, so that a large rewrite does not push the node's
/// own memory out.
const WRITE_SYNC_BYTES: u64 = 32 << 20;

/// A zstd dictionary shared by page files.
pub(crate) struct Dict {
    pub(crate) id: u32,
    pub(crate) raw: Vec<u8>,
    dd: zstd::dict::DecoderDictionary<'static>,
}

impl Dict {
    pub(crate) fn new(id: u32, raw: Vec<u8>) -> Self {
        let dd = zstd::dict::DecoderDictionary::copy(&raw);
        Self { id, raw, dd }
    }
}

struct AlignedBuf {
    ptr: *mut u8,
    cap: usize,
}

impl AlignedBuf {
    fn new(cap: usize) -> Self {
        let cap = cap.max(ALIGN).div_ceil(ALIGN) * ALIGN;
        let ptr = unsafe { alloc_zeroed(Layout::from_size_align(cap, ALIGN).unwrap()) };
        assert!(!ptr.is_null(), "out of memory");
        Self { ptr, cap }
    }

    /// The first `n` bytes, growing the buffer if needed (contents are not
    /// kept).
    fn slice(&mut self, n: usize) -> &mut [u8] {
        if n > self.cap {
            *self = Self::new(n);
        }
        unsafe { std::slice::from_raw_parts_mut(self.ptr, n) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        unsafe { dealloc(self.ptr, Layout::from_size_align(self.cap, ALIGN).unwrap()) }
    }
}

unsafe impl Send for AlignedBuf {}

/// Decompress one stored page (`clen | frame | padding`) into `out`.
fn decode_stored(
    dctx: &mut zstd_safe::DCtx<'static>,
    dict: &Dict,
    stored: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if stored.len() < 4 {
        return Err(corrupt("stored page too short"));
    }
    let clen = rd32(stored, 0) as usize;
    let frame = stored
        .get(4..4 + clen)
        .ok_or_else(|| corrupt("stored page length out of range"))?;
    let size = match zstd_safe::get_frame_content_size(frame) {
        Ok(Some(n)) if n as usize <= MAX_RAW_PAGE => n as usize,
        _ => return Err(corrupt("stored page has no valid size")),
    };
    out.clear();
    out.reserve(size);
    dctx.decompress_using_ddict(out, frame, dict.dd.as_ddict())
        .map_err(|code| {
            corrupt(format!(
                "page does not decompress: {}",
                zstd_safe::get_error_name(code)
            ))
        })?;
    if out.len() != size {
        return Err(corrupt("page decompressed to the wrong size"));
    }
    Ok(())
}

/// Read `[start, start + buf.len())`, short only at the end of the file.
fn read_at(file: &File, buf: &mut [u8], start: u64) -> Result<usize, Error> {
    let mut got = 0usize;
    while got < buf.len() {
        match file.read_at(&mut buf[got..], start + got as u64) {
            Ok(0) => break,
            Ok(r) => got += r,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(got)
}

const READ_CTX_POOL_SLOTS: usize = 64;
const READ_CTX_PROBE_LEN: usize = 4;
const READ_CTX_INIT_BUF: usize = 64 << 10;
const READ_CTX_MAX_BUF: usize = 512 << 10;
const READ_CTX_INIT_SCRATCH: usize = 32 << 10;
const READ_CTX_MAX_SCRATCH: usize = 256 << 10;

struct ReadCtx {
    buf: AlignedBuf,
    dctx: zstd_safe::DCtx<'static>,
    scratch: Vec<u8>,
}

impl ReadCtx {
    fn new() -> Self {
        Self {
            buf: AlignedBuf::new(READ_CTX_INIT_BUF),
            dctx: zstd_safe::DCtx::create(),
            scratch: Vec::with_capacity(READ_CTX_INIT_SCRATCH),
        }
    }

    fn trim_oversized(&mut self) {
        if self.buf.cap > READ_CTX_MAX_BUF {
            self.buf = AlignedBuf::new(READ_CTX_INIT_BUF);
        }
        if self.scratch.capacity() > READ_CTX_MAX_SCRATCH {
            self.scratch = Vec::with_capacity(READ_CTX_INIT_SCRATCH);
        }
    }
}

static READ_CTX_POOL: LazyLock<[Mutex<Option<ReadCtx>>; READ_CTX_POOL_SLOTS]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(None)));

static READ_CTX_HINT: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn pool_start_slot() -> usize {
    thread_local! {
        static SLOT: usize = READ_CTX_HINT.fetch_add(1, Ordering::Relaxed) % READ_CTX_POOL_SLOTS;
    }
    SLOT.try_with(|&s| s).unwrap_or(0)
}

struct ReadCtxLease {
    ctx: Option<ReadCtx>,
    slot: usize,
}

impl ReadCtxLease {
    #[inline]
    fn get_mut(&mut self) -> &mut ReadCtx {
        self.ctx.as_mut().expect("ReadCtxLease active until drop")
    }
}

impl Drop for ReadCtxLease {
    fn drop(&mut self) {
        let Some(mut ctx) = self.ctx.take() else {
            return;
        };
        ctx.trim_oversized();
        let pool = &*READ_CTX_POOL;
        for offset in 0..READ_CTX_PROBE_LEN {
            let idx = (self.slot + offset) % READ_CTX_POOL_SLOTS;
            if let Ok(mut guard) = pool[idx].try_lock() {
                if guard.is_none() {
                    *guard = Some(ctx);
                    return;
                }
            }
        }
    }
}

#[inline]
fn checkout_read_ctx() -> ReadCtxLease {
    let start = pool_start_slot();
    let pool = &*READ_CTX_POOL;
    for offset in 0..READ_CTX_PROBE_LEN {
        let idx = (start + offset) % READ_CTX_POOL_SLOTS;
        if let Ok(mut guard) = pool[idx].try_lock() {
            if let Some(ctx) = guard.take() {
                return ReadCtxLease {
                    ctx: Some(ctx),
                    slot: idx,
                };
            }
        }
    }
    ReadCtxLease {
        ctx: Some(ReadCtx::new()),
        slot: start,
    }
}

/// Open `path` for reads with `O_DIRECT`; `None` where the filesystem or
/// platform has none (tmpfs, non-Linux).
#[cfg(target_os = "linux")]
fn open_direct(path: &Path) -> Result<Option<File>, Error> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(target_os = "linux"))]
fn open_direct(_path: &Path) -> Result<Option<File>, Error> {
    Ok(None)
}

#[inline]
fn fadvise_random(file: &File) {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}

#[inline]
fn fadvise_dontneed(file: &File) {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = file;
}

/// Borrow a pooled reusable Zstd decompression context (`DCtx`).
#[inline]
pub(crate) fn with_thread_dctx<R>(f: impl FnOnce(&mut zstd_safe::DCtx<'static>) -> R) -> R {
    let mut lease = checkout_read_ctx();
    f(&mut lease.get_mut().dctx)
}

/// Borrow a pooled scratch buffer (cleared) and Zstd decompression context
/// (`DCtx`) from a single lease.
#[inline]
pub(crate) fn with_read_scratch_and_dctx<R>(
    f: impl FnOnce(&mut Vec<u8>, &mut zstd_safe::DCtx<'static>) -> R,
) -> R {
    let mut lease = checkout_read_ctx();
    let ctx = lease.get_mut();
    ctx.scratch.clear();
    f(&mut ctx.scratch, &mut ctx.dctx)
}

/// Decompress a zstd frame written with `dict` (or with none) using a
/// caller-supplied `DCtx`, holding at most `max_raw` bytes.
pub(crate) fn decompress_frame_dctx(
    dctx: &mut zstd_safe::DCtx<'static>,
    frame: &[u8],
    dict: &Dict,
    max_raw: usize,
    what: &str,
) -> Result<Vec<u8>, Error> {
    let size = match zstd_safe::get_frame_content_size(frame) {
        Ok(Some(n)) if n as usize <= max_raw => n as usize,
        _ => return Err(corrupt(format!("{what}: no valid zstd frame"))),
    };
    let mut out = Vec::with_capacity(size);
    dctx.decompress_using_ddict(&mut out, frame, dict.dd.as_ddict())
        .map_err(|code| {
            corrupt(format!(
                "{what} does not decompress: {}",
                zstd_safe::get_error_name(code)
            ))
        })?;
    if out.len() != size {
        return Err(corrupt(format!("{what} decompressed to the wrong size")));
    }
    Ok(out)
}

/// Decompress a zstd frame written with `dict` (or with none) that holds at
/// most `max_raw` bytes.
pub(crate) fn decompress_frame(
    frame: &[u8],
    dict: &Dict,
    max_raw: usize,
    what: &str,
) -> Result<Vec<u8>, Error> {
    with_thread_dctx(|dctx| decompress_frame_dctx(dctx, frame, dict, max_raw, what))
}

pub(crate) fn data_path(base: &Path) -> PathBuf {
    with_ext(base, "v4")
}
pub(crate) fn index_path(base: &Path) -> PathBuf {
    with_ext(base, "cidx")
}
pub(crate) fn bloom_path(base: &Path) -> PathBuf {
    with_ext(base, "bloom")
}

fn with_ext(base: &Path, ext: &str) -> PathBuf {
    let mut s = base.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

/// Write `bytes` to `path` and make them durable.
pub(crate) fn write_file_synced(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> Result<(), Error> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// An immutable page file, open for reads.
pub(crate) struct PageFile {
    pub(crate) fid: u32,
    pub(crate) storage: bool,
    /// Path without extension.
    pub(crate) base: PathBuf,
    /// For lookups: one page at a place of its own, through the kernel's
    /// page cache. It holds the stored pages the store's own cache of
    /// decompressed pages has no room for, sizes itself to the memory that
    /// is free, and outlives the process.
    file: File,
    /// For reads front to back (merges, rewrites, filter builds): direct
    /// where the filesystem can, so that passing over a file does not fill
    /// the kernel's page cache with it.
    seq: File,
    pub(crate) index: Index,
    pub(crate) dict: Arc<Dict>,
}

pub(crate) type CoalescedPages = Vec<(u32, Arc<[u8]>)>;

impl PageFile {
    pub(crate) fn open(
        base: &Path,
        fid: u32,
        storage: bool,
        dict: Arc<Dict>,
    ) -> Result<Self, Error> {
        let index = Index::parse(&std::fs::read(index_path(base))?)?;
        if index.key_len() != key_len(storage) {
            return Err(corrupt(format!("{base:?}: index of the wrong kind")));
        }
        let path = data_path(base);
        let seq = match open_direct(&path)? {
            Some(f) => f,
            None => File::open(&path)?,
        };
        let file = File::open(&path)?;
        // Lookups read single pages all over the file: no readahead. Advice
        // only.
        fadvise_random(&file);
        let len = file.metadata()?.len();
        if len != index.data_len() {
            return Err(corrupt(format!(
                "{path:?}: {len} bytes, its index describes {}",
                index.data_len()
            )));
        }
        Ok(Self {
            fid,
            storage,
            base: base.to_path_buf(),
            file,
            seq,
            index,
            dict,
        })
    }

    pub(crate) fn data_len(&self) -> u64 {
        self.index.data_len()
    }

    /// Hint the kernel that page `c` will be read shortly, allowing non-blocking
    /// device readahead across a batch of uncached pages.
    #[inline]
    pub(crate) fn advise_willneed(&self, c: usize) {
        let (off, end) = self.index.range(c);
        self.advise_willneed_range(off, end);
    }

    /// Hint the kernel that byte range `[off, end)` will be read shortly.
    #[inline]
    pub(crate) fn advise_willneed_range(&self, off: u64, end: u64) {
        #[cfg(target_os = "linux")]
        if end > off {
            unsafe {
                libc::posix_fadvise(
                    self.file.as_raw_fd(),
                    off as libc::off_t,
                    (end - off) as libc::off_t,
                    libc::POSIX_FADV_WILLNEED,
                );
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (off, end);
    }

    /// Read `[off, end)` into `buf`.
    fn read_range<'a>(
        &self,
        buf: &'a mut AlignedBuf,
        off: u64,
        end: u64,
    ) -> Result<&'a [u8], Error> {
        let b = buf.slice((end - off) as usize);
        let got = read_at(&self.file, b, off)?;
        if (got as u64) < end - off {
            return Err(corrupt(format!("{:?}: short read at {off}", self.base)));
        }
        Ok(b)
    }

    /// Read and decompress page `c`: from the kernel's page cache, or the
    /// device.
    pub(crate) fn read_page(&self, c: usize) -> Result<Arc<[u8]>, Error> {
        let (off, end) = self.index.range(c);
        let mut lease = checkout_read_ctx();
        let ctx = lease.get_mut();
        let start = std::time::Instant::now();
        let stored = self.read_range(&mut ctx.buf, off, end)?;
        io_stats().note_read(end - off, start.elapsed());
        decode_stored(&mut ctx.dctx, &self.dict, stored, &mut ctx.scratch)
            .map_err(|e| corrupt(format!("{:?} page {c}: {e}", self.base)))?;
        Ok(Arc::from(ctx.scratch.as_slice()))
    }

    /// Read and decompress a sorted batch of pages in one coalesced `pread`
    /// over `[first_off, last_end)` for startup page-cache warmup, without
    /// counting against online lookup device-read statistics.
    pub(crate) fn read_pages_coalesced(
        &self,
        pages: &[u32],
    ) -> Result<(CoalescedPages, u64), Error> {
        let Some((&first_page, &last_page)) = pages.first().zip(pages.last()) else {
            return Ok((Vec::new(), 0));
        };
        let first_off = self.index.range(first_page as usize).0;
        let last_end = self.index.range(last_page as usize).1;
        let span_bytes = last_end
            .checked_sub(first_off)
            .ok_or_else(|| corrupt(format!("{:?} non-monotonic page span", self.base)))?;
        let mut lease = checkout_read_ctx();
        let ctx = lease.get_mut();
        let span = self.read_range(&mut ctx.buf, first_off, last_end)?;
        let mut out = Vec::with_capacity(pages.len());
        for &c in pages {
            let (off, end) = self.index.range(c as usize);
            let rel_off = off
                .checked_sub(first_off)
                .and_then(|v| usize::try_from(v).ok());
            let rel_end = end
                .checked_sub(first_off)
                .and_then(|v| usize::try_from(v).ok());
            let Some(stored) = rel_off
                .zip(rel_end)
                .filter(|(s, e)| s <= e)
                .and_then(|(s, e)| span.get(s..e))
            else {
                return Err(corrupt(format!(
                    "{:?} page {c} range {off}..{end} outside coalesced span {first_off}..{last_end}",
                    self.base
                )));
            };
            decode_stored(&mut ctx.dctx, &self.dict, stored, &mut ctx.scratch)
                .map_err(|e| corrupt(format!("{:?} page {c}: {e}", self.base)))?;
            out.push((c, Arc::from(ctx.scratch.as_slice())));
        }
        Ok((out, span_bytes))
    }
}

impl std::fmt::Debug for PageFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageFile")
            .field("fid", &self.fid)
            .field("base", &self.base)
            .finish()
    }
}

/// Reads a page file front to back in large windows, for merges, scans and
/// rewrites. It does not go through the page cache.
pub(crate) struct SeqReader {
    file: Arc<PageFile>,
    buf: AlignedBuf,
    wstart: u64,
    wlen: usize,
    /// Where the part of the file to be read ends: windows stop there.
    end: u64,
    dctx: zstd_safe::DCtx<'static>,
    scratch: Vec<u8>,
    /// Bytes read from the device so far.
    pub(crate) io_bytes: u64,
}

impl SeqReader {
    pub(crate) fn new(file: Arc<PageFile>) -> Self {
        let end = file.data_len();
        Self::until(file, end)
    }

    /// A reader of the pages before byte `end` of the file: one of a few
    /// pages does not read a whole window for them.
    pub(crate) fn until(file: Arc<PageFile>, end: u64) -> Self {
        Self {
            file,
            end,
            buf: AlignedBuf::new(ALIGN),
            wstart: 0,
            wlen: 0,
            dctx: zstd_safe::DCtx::create(),
            scratch: Vec::new(),
            io_bytes: 0,
        }
    }

    /// The stored bytes of page `c`.
    pub(crate) fn stored(&mut self, c: usize) -> Result<&[u8], Error> {
        let (off, end) = self.file.index.range(c);
        if off < self.wstart || end > self.wstart + self.wlen as u64 {
            let flen = self.file.data_len().min(self.end.max(end));
            self.wstart = off & !(ALIGN as u64 - 1);
            let want = ((flen - self.wstart) as usize)
                .min(SEQ_WINDOW)
                .max((end - self.wstart) as usize)
                .div_ceil(ALIGN)
                * ALIGN;
            let b = self.buf.slice(want);
            self.wlen = read_at(&self.file.seq, b, self.wstart)?;
            self.io_bytes += self.wlen as u64;
            if end > self.wstart + self.wlen as u64 {
                return Err(corrupt(format!(
                    "{:?}: short read at {off}",
                    self.file.base
                )));
            }
        }
        let s = (off - self.wstart) as usize;
        Ok(&self.buf.slice(self.wlen)[s..s + (end - off) as usize])
    }

    /// Page `c`, decompressed.
    pub(crate) fn page(&mut self, c: usize) -> Result<&[u8], Error> {
        let (off, end) = self.file.index.range(c);
        self.stored(c)?;
        let s = (off - self.wstart) as usize;
        let stored = &self.buf.slice(self.wlen)[s..s + (end - off) as usize];
        let (dict, base) = (&self.file.dict, &self.file.base);
        decode_stored(&mut self.dctx, dict, stored, &mut self.scratch)
            .map_err(|e| corrupt(format!("{base:?} page {c}: {e}")))?;
        Ok(&self.scratch)
    }
}

/// One version, owned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rec {
    pub(crate) key: [u8; 64],
    pub(crate) block: u64,
    pub(crate) val: Val,
}

/// The versions of a page file in order, optionally only those of keys in
/// `[lo, hi)`, with a block in `[from, to]`.
pub(crate) struct Cursor {
    seq: SeqReader,
    storage: bool,
    next_page: usize,
    end_page: usize,
    buf: Vec<Rec>,
    pos: usize,
    lo: Option<[u8; 64]>,
    hi: Option<[u8; 64]>,
    from: u64,
    to: u64,
}

impl Cursor {
    pub(crate) fn new(
        file: Arc<PageFile>,
        lo: Option<[u8; 64]>,
        hi: Option<[u8; 64]>,
        from: u64,
        to: u64,
    ) -> Self {
        let storage = file.storage;
        let k = key_len(storage);
        let n = file.index.pages();
        // The index places a key only up to the pages sharing its window:
        // start at the first of them, end after the last.
        let start = lo
            .as_ref()
            .and_then(|lo| file.index.floor_range(&lo[..k], 0))
            .map_or(0, |r| r.0);
        let end = match &hi {
            // The page holding the floor of `hi` may still hold smaller keys.
            Some(hi) => file
                .index
                .floor_range(&hi[..k], 0)
                .map_or(0, |r| r.1 + 1)
                .min(n),
            None => n,
        };
        // A scan of a few pages does not read a whole window for them.
        let until = match end.checked_sub(1) {
            Some(last) if end < n => file.index.range(last).1,
            _ => file.data_len(),
        };
        Self {
            seq: SeqReader::until(file, until),
            storage,
            next_page: start,
            end_page: end,
            buf: Vec::new(),
            pos: 0,
            lo,
            hi,
            from,
            to,
        }
    }

    /// Bytes read from the device so far.
    pub(crate) fn io_bytes(&self) -> u64 {
        self.seq.io_bytes
    }

    pub(crate) fn peek(&mut self) -> Result<Option<&Rec>, Error> {
        while self.pos >= self.buf.len() {
            if self.next_page >= self.end_page {
                return Ok(None);
            }
            let c = self.next_page;
            self.next_page += 1;
            self.buf.clear();
            self.pos = 0;
            let (storage, from, to) = (self.storage, self.from, self.to);
            let k = key_len(storage);
            let (lo, hi) = (&self.lo, &self.hi);
            let buf = &mut self.buf;
            let page = self.seq.page(c)?;
            codec::for_each(page, storage, |key, block, val| {
                if block >= from
                    && block <= to
                    && lo.as_ref().is_none_or(|lo| key >= &lo[..k])
                    && hi.as_ref().is_none_or(|hi| key < &hi[..k])
                {
                    let mut kk = [0u8; 64];
                    kk[..k].copy_from_slice(key);
                    buf.push(Rec {
                        key: kk,
                        block,
                        val,
                    });
                }
            })?;
        }
        Ok(Some(&self.buf[self.pos]))
    }

    pub(crate) fn next(&mut self) -> Result<Option<Rec>, Error> {
        if self.peek()?.is_none() {
            return Ok(None);
        }
        self.pos += 1;
        Ok(Some(self.buf[self.pos - 1]))
    }
}

/// K-way merge of cursors in (key, block) order. Inputs may repeat a
/// version (a segment that overlaps a file already merged); the later input
/// wins and the repeats are dropped.
pub(crate) struct MergeIter {
    inputs: Vec<Cursor>,
    heap: BinaryHeap<std::cmp::Reverse<([u8; 64], u64, usize)>>,
}

impl MergeIter {
    pub(crate) fn new(mut inputs: Vec<Cursor>) -> Result<Self, Error> {
        let mut heap = BinaryHeap::new();
        for (i, c) in inputs.iter_mut().enumerate() {
            if let Some(r) = c.peek()? {
                heap.push(std::cmp::Reverse((r.key, r.block, i)));
            }
        }
        Ok(Self { inputs, heap })
    }

    pub(crate) fn io_bytes(&self) -> u64 {
        self.inputs.iter().map(Cursor::io_bytes).sum()
    }

    /// Key and block of the next version.
    pub(crate) fn peek(&self) -> Option<([u8; 64], u64)> {
        self.heap
            .peek()
            .map(|std::cmp::Reverse((k, b, _))| (*k, *b))
    }

    fn pop(&mut self) -> Result<Option<Rec>, Error> {
        let Some(std::cmp::Reverse((_, _, i))) = self.heap.pop() else {
            return Ok(None);
        };
        let r = self.inputs[i].next()?.expect("peeked");
        if let Some(n) = self.inputs[i].peek()? {
            self.heap.push(std::cmp::Reverse((n.key, n.block, i)));
        }
        Ok(Some(r))
    }

    pub(crate) fn next(&mut self) -> Result<Option<Rec>, Error> {
        let Some(mut r) = self.pop()? else {
            return Ok(None);
        };
        // The heap orders equal (key, block) by input, so the last one popped
        // is the latest input's.
        while self.peek() == Some((r.key, r.block)) {
            r = self.pop()?.expect("peeked");
        }
        Ok(Some(r))
    }
}

// ---------------------------------------------------------------------------
// blocked bloom filter: one 512-bit block per key, 7 probes, ~10 bits/key
// ---------------------------------------------------------------------------

enum BloomBits {
    Heap(Vec<u64>),
    Mapped(Mmap),
}

pub(crate) struct Bloom {
    bits: BloomBits,
    nblocks: u64,
}

/// Two hash words of a key. Keys are keccak hashes, so their own bytes
/// serve; a storage key mixes in the address, since slot hashes repeat
/// across contracts.
#[inline]
pub(crate) fn key_hashes(key: &[u8]) -> (u64, u64) {
    let n = key.len();
    let a = u64::from_le_bytes(key[n - 8..n].try_into().unwrap());
    let b = u64::from_le_bytes(key[n - 16..n - 8].try_into().unwrap());
    let (c, d) = if n == 64 {
        (
            u64::from_le_bytes(key[24..32].try_into().unwrap()),
            u64::from_le_bytes(key[16..24].try_into().unwrap()),
        )
    } else {
        (0, 0)
    };
    (a ^ c.rotate_left(17), b ^ d.rotate_left(31))
}

impl Bloom {
    pub(crate) fn new(keys: u64) -> Self {
        let nblocks = (keys.saturating_mul(10)).div_ceil(512).max(1);
        Self {
            bits: BloomBits::Heap(vec![0; (nblocks * 8) as usize]),
            nblocks,
        }
    }

    pub(crate) fn insert(&mut self, key: &[u8]) {
        let (h1, h2) = key_hashes(key);
        self.insert_hashes(h1, h2);
    }

    pub(crate) fn insert_hashes(&mut self, h1: u64, mut h2: u64) {
        let BloomBits::Heap(bits) = &mut self.bits else {
            panic!("cannot insert into a read-only mapped bloom filter");
        };
        let b = ((h1 % self.nblocks) * 8) as usize;
        for _ in 0..7 {
            let bit = (h2 & 511) as usize;
            bits[b + bit / 64] |= 1 << (bit % 64);
            h2 >>= 9;
        }
    }

    #[inline]
    pub(crate) fn may_contain(&self, key: &[u8]) -> bool {
        let (h1, mut h2) = key_hashes(key);
        let b = ((h1 % self.nblocks) * 8) as usize;
        match &self.bits {
            BloomBits::Heap(bits) => {
                for _ in 0..7 {
                    let bit = (h2 & 511) as usize;
                    if bits[b + bit / 64] & (1 << (bit % 64)) == 0 {
                        return false;
                    }
                    h2 >>= 9;
                }
            }
            BloomBits::Mapped(mmap) => {
                let bytes = &mmap.as_slice()[8..];
                for _ in 0..7 {
                    let bit = (h2 & 511) as usize;
                    let word_idx = b + bit / 64;
                    let off = word_idx * 8;
                    let word = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                    if word & (1 << (bit % 64)) == 0 {
                        return false;
                    }
                    h2 >>= 9;
                }
            }
        }
        true
    }

    pub(crate) fn mem_bytes(&self) -> u64 {
        self.nblocks * 64
    }

    #[cfg(test)]
    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self.bits, BloomBits::Mapped(_))
    }

    /// Stream `nblocks u64 | bits | crc32` (little-endian) from a heap-built
    /// filter to `path` and sync it without allocating a full-file buffer.
    pub(crate) fn write_synced(&self, path: &Path) -> Result<(), Error> {
        const CHUNK_BYTES: usize = 64 << 10;
        const CHUNK_WORDS: usize = CHUNK_BYTES / 8;

        let BloomBits::Heap(bits) = &self.bits else {
            return Err(corrupt("cannot serialize mapped filter"));
        };

        let file = File::create(path)?;
        let mut writer = BufWriter::with_capacity(CHUNK_BYTES, file);
        let mut hasher = crc32fast::Hasher::new();

        let hdr = self.nblocks.to_le_bytes();
        hasher.update(&hdr);
        writer.write_all(&hdr)?;

        let mut buf = vec![0u8; CHUNK_BYTES];
        for chunk in bits.chunks(CHUNK_WORDS) {
            let n = chunk.len() * 8;
            for (dst, &word) in buf[..n].chunks_exact_mut(8).zip(chunk) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n])?;
        }

        let crc = hasher.finalize().to_le_bytes();
        writer.write_all(&crc)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        Ok(())
    }

    pub(crate) fn load(path: &Path) -> Result<Self, Error> {
        let bad = || corrupt("malformed filter");
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 8 {
            return Err(bad());
        }
        let mut hdr = [0u8; 8];
        if read_at(&file, &mut hdr, 0)? < 8 {
            return Err(bad());
        }
        let nblocks = rd64(&hdr, 0);
        if nblocks == 0 {
            return Err(bad());
        }
        let body_u64 = nblocks
            .checked_mul(64)
            .and_then(|n| n.checked_add(8))
            .ok_or_else(bad)?;

        if Some(file_len) == body_u64.checked_add(4) {
            let mut hasher = crc32fast::Hasher::new();
            let mut buf = vec![0u8; 64 << 10];
            let mut off = 0u64;
            while off < body_u64 {
                let want = (body_u64 - off).min(buf.len() as u64) as usize;
                let got = read_at(&file, &mut buf[..want], off)?;
                if got < want {
                    return Err(bad());
                }
                hasher.update(&buf[..got]);
                off += got as u64;
            }
            let mut crc_bytes = [0u8; 4];
            if read_at(&file, &mut crc_bytes, body_u64)? < 4 {
                return Err(bad());
            }
            if hasher.finalize() != rd32(&crc_bytes, 0) {
                return Err(corrupt("filter checksum mismatch"));
            }
        } else if file_len != body_u64 {
            // Legacy checksum-less filter compatibility (the prototype wrote no
            // trailing CRC32); any other length is malformed.
            return Err(bad());
        }

        let map_len = usize::try_from(body_u64).map_err(|_| bad())?;
        let mmap = Mmap::open_file(&file, map_len, false)?;
        Ok(Self {
            bits: BloomBits::Mapped(mmap),
            nblocks,
        })
    }
}

// ---------------------------------------------------------------------------
// writer
// ---------------------------------------------------------------------------

pub(crate) struct WriterOut {
    pub(crate) records: u64,
    pub(crate) bytes: u64,
    pub(crate) distinct: u64,
    pub(crate) bloom: Option<Bloom>,
    pub(crate) first_key: Option<[u8; 64]>,
}

/// Writes one page file. Nothing is visible to readers until the caller
/// lists the file in the manifest.
pub(crate) struct PageWriter {
    base: PathBuf,
    k: usize,
    data: BufWriter<File>,
    comp: zstd::bulk::Compressor<'static>,
    enc: PageEnc,
    raw: Vec<u8>,
    frame: Vec<u8>,
    offset: u64,
    synced: u64,
    index: IndexBuilder,
    records: u64,
    copied: u64,
    bloom: Option<Bloom>,
    last: [u8; 64],
    have_last: bool,
    first_key: Option<[u8; 64]>,
    distinct: u64,
}

impl PageWriter {
    /// `bloom_keys`: build a filter of the keys, sized for that many.
    pub(crate) fn new(
        base: &Path,
        storage: bool,
        dict: &Dict,
        level: i32,
        bloom_keys: Option<u64>,
    ) -> Result<Self, Error> {
        let mut comp = zstd::bulk::Compressor::with_dictionary(level, &dict.raw)?;
        comp.set_parameter(zstd_safe::CParameter::ChecksumFlag(true))?;
        Ok(Self {
            base: base.to_path_buf(),
            k: key_len(storage),
            data: BufWriter::with_capacity(1 << 20, File::create(data_path(base))?),
            comp,
            enc: PageEnc::new(storage),
            raw: Vec::new(),
            frame: Vec::new(),
            offset: 0,
            synced: 0,
            index: IndexBuilder::new(key_len(storage)),
            records: 0,
            copied: 0,
            bloom: bloom_keys.map(Bloom::new),
            last: [0; 64],
            have_last: false,
            first_key: None,
            distinct: 0,
        })
    }

    /// Bytes written so far, the open page aside.
    pub(crate) fn bytes(&self) -> u64 {
        self.offset
    }

    /// Whether the open page is short enough that the next stored page
    /// should be merged into it instead of copied after it.
    pub(crate) fn open_page_is_short(&self) -> bool {
        self.enc.len() > 0 && self.enc.size() < page_target() / 2
    }

    /// Whether the file may end before `key`: the last record is known (it
    /// was added, not copied in a page) and is of another key. A key's
    /// versions never span files.
    pub(crate) fn can_cut_before(&self, key: &[u8]) -> bool {
        self.have_last && self.last[..self.k] != *key
    }

    fn note_first(&mut self, key: &[u8]) {
        if self.first_key.is_none() {
            let mut k = [0u8; 64];
            k[..self.k].copy_from_slice(key);
            self.first_key = Some(k);
        }
    }

    pub(crate) fn add(&mut self, key: &[u8], block: u64, val: &Val) -> Result<(), Error> {
        if self.enc.len() > 0 && self.enc.size() >= page_target() {
            self.flush_page()?;
        }
        if self.enc.len() == 0 {
            self.index.push(key, block, self.offset);
            self.note_first(key);
        }
        if !self.have_last || self.last[..self.k] != *key {
            self.distinct += 1;
            if let Some(b) = &mut self.bloom {
                b.insert(key);
            }
            self.last[..self.k].copy_from_slice(key);
            self.have_last = true;
        }
        self.enc.add(key, block, val);
        self.records += 1;
        Ok(())
    }

    fn flush_page(&mut self) -> Result<(), Error> {
        self.enc.finish(&mut self.raw);
        self.frame.clear();
        self.frame
            .reserve(zstd_safe::compress_bound(self.raw.len()));
        self.comp.compress_to_buffer(&self.raw, &mut self.frame)?;
        self.data
            .write_all(&(self.frame.len() as u32).to_le_bytes())?;
        self.data.write_all(&self.frame)?;
        let len = 4 + self.frame.len() as u64;
        let padded = len.div_ceil(UNIT) * UNIT;
        self.data
            .write_all(&[0u8; UNIT as usize][..(padded - len) as usize])?;
        self.offset += padded;
        self.relieve_page_cache()
    }

    /// Append a page as stored in another file with this writer's
    /// dictionary: `stored` is its bytes on disk, length header and padding
    /// included, `records` its record count and `(first_key, first_block)`
    /// its first record. The page before it is closed.
    pub(crate) fn copy_page(
        &mut self,
        first_key: &[u8],
        first_block: u64,
        stored: &[u8],
        records: u64,
    ) -> Result<(), Error> {
        if self.enc.len() > 0 {
            self.flush_page()?;
        }
        debug_assert_eq!(stored.len() as u64 % UNIT, 0);
        self.index.push(first_key, first_block, self.offset);
        self.note_first(first_key);
        self.data.write_all(stored)?;
        self.offset += stored.len() as u64;
        self.records += records;
        self.copied += 1;
        // The copied page's keys are unknown here: the next key added counts
        // as new, and callers do not ask for a filter or a distinct count.
        self.have_last = false;
        self.relieve_page_cache()
    }

    fn relieve_page_cache(&mut self) -> Result<(), Error> {
        if self.offset - self.synced < WRITE_SYNC_BYTES {
            return Ok(());
        }
        self.data.flush()?;
        let f = self.data.get_ref();
        f.sync_data()?;
        // Advice only.
        fadvise_dontneed(f);
        self.synced = self.offset;
        Ok(())
    }

    /// Close the file and make it durable, with its index and filter.
    pub(crate) fn finish(mut self) -> Result<WriterOut, Error> {
        if self.enc.len() > 0 {
            self.flush_page()?;
        }
        self.data.flush()?;
        let f = self.data.get_ref();
        f.sync_all()?;
        fadvise_dontneed(f);
        write_file_synced(&index_path(&self.base), &self.index.finish(self.offset)?)?;
        let bloom = if let Some(b) = self.bloom.take() {
            let path = bloom_path(&self.base);
            b.write_synced(&path)?;
            drop(b);
            Some(Bloom::load(&path)?)
        } else {
            None
        };
        Ok(WriterOut {
            records: self.records,
            bytes: self.offset,
            distinct: self.distinct,
            bloom,
            first_key: self.first_key,
        })
    }
}

/// Remove a page file's data, index and filter.
pub(crate) fn remove_page_file(base: &Path) {
    for path in [data_path(base), index_path(base), bloom_path(base)] {
        let _ = std::fs::remove_file(path);
    }
}

/// Train a dictionary on raw pages built from `recs` (sorted versions of
/// one kind). Too few samples for zstd's trainer yield an empty dictionary,
/// which compresses as none.
pub(crate) fn train_dict<'a>(storage: bool, samples: impl Iterator<Item = &'a [Rec]>) -> Vec<u8> {
    let k = key_len(storage);
    let mut pages: Vec<Vec<u8>> = Vec::new();
    let mut enc = PageEnc::new(storage);
    for recs in samples {
        for r in recs {
            if enc.len() > 0 && enc.size() >= page_target() {
                let mut page = Vec::new();
                enc.finish(&mut page);
                pages.push(page);
            }
            enc.add(&r.key[..k], r.block, &r.val);
        }
        if enc.len() > 0 {
            let mut page = Vec::new();
            enc.finish(&mut page);
            pages.push(page);
        }
    }
    let total: usize = pages.iter().map(Vec::len).sum();
    if pages.len() < 8 || total < 64 << 10 {
        return Vec::new();
    }
    zstd::dict::from_samples(&pages, DICT_BYTES.min(total / 8)).unwrap_or_default()
}

/// Size of a trained dictionary.
const DICT_BYTES: usize = 112 << 10;

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("leafage-v4-file-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_key(i: u32) -> [u8; 64] {
        let mut k = [0u8; 64];
        for (j, c) in k.chunks_mut(4).enumerate() {
            c.copy_from_slice(
                &(i.wrapping_mul(2654435761).rotate_left(j as u32) ^ j as u32).to_le_bytes(),
            );
        }
        k
    }

    #[test]
    fn bloom_round_trip_and_unlink_survival() {
        let dir = test_dir("bloom-round-trip");
        let path = dir.join("seg.bloom");

        let mut b = Bloom::new(1000);
        assert!(!b.is_mapped());
        let expected_mem = b.mem_bytes();
        for i in 0..1000 {
            b.insert(&test_key(i));
        }
        b.write_synced(&path).unwrap();
        drop(b);

        let mapped = Bloom::load(&path).unwrap();
        assert!(mapped.is_mapped());
        assert_eq!(mapped.mem_bytes(), expected_mem);
        assert!((0..1000).all(|i| mapped.may_contain(&test_key(i))));
        let fp = (1000..21000)
            .filter(|i| mapped.may_contain(&test_key(*i)))
            .count();
        assert!(fp < 600, "false positives {fp} of 20000");

        // Unlinking the underlying file keeps the existing read-only mapping readable,
        // and attempting to re-serialize a mapped filter is explicitly rejected.
        assert!(mapped.write_synced(&dir.join("other.bloom")).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!((0..1000).all(|i| mapped.may_contain(&test_key(i))));

        drop(mapped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bloom_load_validation_and_legacy_format() {
        let dir = test_dir("bloom-validation");
        let path = dir.join("seg.bloom");

        let mut b = Bloom::new(200);
        for i in 0..200 {
            b.insert(&test_key(i));
        }
        b.write_synced(&path).unwrap();
        let valid = std::fs::read(&path).unwrap();

        // Legacy checksum-less format (without the trailing 4-byte CRC32).
        let legacy_path = dir.join("legacy.bloom");
        std::fs::write(&legacy_path, &valid[..valid.len() - 4]).unwrap();
        let legacy = Bloom::load(&legacy_path).unwrap();
        assert!(legacy.is_mapped());
        assert!((0..200).all(|i| legacy.may_contain(&test_key(i))));

        // Corrupted payload triggers CRC32 mismatch.
        let mut bad_crc = valid.clone();
        bad_crc[20] ^= 4;
        let bad_crc_path = dir.join("bad-crc.bloom");
        std::fs::write(&bad_crc_path, &bad_crc).unwrap();
        assert!(Bloom::load(&bad_crc_path).is_err());

        // Zero nblocks is rejected (both with and without trailing CRC).
        let zero_path = dir.join("zero.bloom");
        std::fs::write(&zero_path, [0u8; 12]).unwrap();
        assert!(Bloom::load(&zero_path).is_err());
        std::fs::write(&zero_path, [0u8; 8]).unwrap();
        assert!(Bloom::load(&zero_path).is_err());

        // Truncated (< 8 bytes and mid-body) and oversized files are rejected.
        let trunc_path = dir.join("trunc.bloom");
        std::fs::write(&trunc_path, &valid[..4]).unwrap();
        assert!(Bloom::load(&trunc_path).is_err());
        std::fs::write(&trunc_path, &valid[..valid.len() - 12]).unwrap();
        assert!(Bloom::load(&trunc_path).is_err());

        let mut oversized = valid;
        oversized.extend_from_slice(&[0u8; 4]);
        let over_path = dir.join("oversized.bloom");
        std::fs::write(&over_path, &oversized).unwrap();
        assert!(Bloom::load(&over_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_writer_finish_publishes_mapped_bloom() {
        let dir = test_dir("writer-mapped-bloom");
        let base = dir.join("seg-0001");
        let dict = Dict::new(0, Vec::new());

        let mut keys: Vec<[u8; 64]> = (0..32u32).map(test_key).collect();
        keys.sort();

        let mut w = PageWriter::new(&base, true, &dict, 3, Some(64)).unwrap();
        for (i, k) in keys.iter().enumerate() {
            w.add(k, i as u64 + 1, &Val::Storage([i as u8; 32]))
                .unwrap();
        }
        let out = w.finish().unwrap();
        let bloom = out.bloom.expect("bloom requested");
        assert!(bloom.is_mapped());
        assert!(keys.iter().all(|k| bloom.may_contain(k)));

        drop(bloom);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_ctx_pool_trims_oversized_buffers_and_bounds_concurrency() {
        // Oversized scratch is trimmed on normal lease drop and cleared on checkout.
        with_read_scratch_and_dctx(|scratch, _dctx| {
            scratch.resize(READ_CTX_MAX_SCRATCH + (64 << 10), 0xAB);
            assert!(scratch.capacity() > READ_CTX_MAX_SCRATCH);
        });
        with_read_scratch_and_dctx(|scratch, _dctx| {
            assert!(scratch.is_empty());
            assert!(scratch.capacity() <= READ_CTX_MAX_SCRATCH);
        });

        // Oversized AlignedBuf is trimmed even when unwinding from a panic.
        let res = std::panic::catch_unwind(|| {
            let mut lease = checkout_read_ctx();
            let _ = lease.get_mut().buf.slice(READ_CTX_MAX_BUF + (128 << 10));
            assert!(lease.get_mut().buf.cap > READ_CTX_MAX_BUF);
            panic!("simulated panic during read");
        });
        assert!(res.is_err());
        {
            let mut lease = checkout_read_ctx();
            assert!(lease.get_mut().buf.cap <= READ_CTX_MAX_BUF);
        }

        // Pre-populate all 64 slots, then launch 80 concurrent threads at a barrier:
        // all 64 slots are checked out while 16 overflow threads allocate non-blocking
        // fallback contexts, and on drop excess contexts are discarded rather than retained.
        for slot in READ_CTX_POOL.iter() {
            let mut guard = slot.lock().unwrap();
            if guard.is_none() {
                *guard = Some(ReadCtx::new());
            }
        }
        let threads = READ_CTX_POOL_SLOTS + 16;
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let remaining_at_peak = AtomicUsize::new(usize::MAX);
        std::thread::scope(|scope| {
            for thread_id in 0..threads {
                let b = barrier.clone();
                let rem = &remaining_at_peak;
                scope.spawn(move || {
                    with_read_scratch_and_dctx(|scratch, _dctx| {
                        scratch.extend_from_slice(b"probe");
                        b.wait();
                        if thread_id == 0 {
                            let still_parked = READ_CTX_POOL
                                .iter()
                                .filter(|slot| slot.lock().unwrap().is_some())
                                .count();
                            rem.store(still_parked, Ordering::Relaxed);
                        }
                        b.wait();
                    });
                });
            }
        });
        assert!(
            remaining_at_peak.load(Ordering::Relaxed) < 16,
            "pool slots were not drained during >64-thread burst"
        );
        let populated = READ_CTX_POOL
            .iter()
            .filter(|slot| slot.lock().unwrap().is_some())
            .count();
        assert!(
            (READ_CTX_POOL_SLOTS - READ_CTX_PROBE_LEN..=READ_CTX_POOL_SLOTS).contains(&populated),
            "expected nearly full bounded pool after burst, got {populated}"
        );
    }
}
