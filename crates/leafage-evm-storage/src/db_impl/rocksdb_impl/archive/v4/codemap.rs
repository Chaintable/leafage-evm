//! Where the code of a hash is in `code.dat`: the table of a schema v4
//! archive's contract code, saved to a file and mapped.
//!
//! `code.idx` has the place of every code in the order written, and lookups
//! go by hash. The table sorted by hash used to be an array on the heap, 16
//! bytes per code, built at every open from all of `code.idx` and sorted
//! again whenever codes were added to it. On a chain that makes contracts
//! by the hundred million that is gigabytes the kernel cannot take back,
//! twice as much whenever the array has to grow, and an open that reads and
//! sorts all of it. This module can keep the table in [`FILE`] instead:
//!
//! - the file is written once, front to back, and never changed; lookups
//!   read it through a read-only mapping, so its pages are the kernel's and
//!   a node short of memory gives the cold ones up;
//! - the codes written since it was saved are few and stay on the heap, in
//!   sorted runs ([`Runs`]);
//! - once those are a share of the table ([`MERGE_SHARE`]) a background
//!   thread writes the next file from the old one and the runs, in one pass
//!   over both, and the mapping is swapped. No copy of the table is ever on
//!   the heap. The pass checks what it reads of the old file, so that
//!   damage is not copied under a checksum that says there is none.
//!
//! There is a file only where one is set to be made, from the number of
//! codes set on: a lookup that has to read a page of it is slower than one
//! in memory, and the table of most chains is small. Without one all codes
//! are in the runs, and nothing here touches the device.
//!
//! The file is derived from `code.idx` and is not in the manifest: it has
//! the record of `code.idx` it ends at. An open takes the file when that
//! record is still there, reads the records after it, and builds the file
//! again when it is missing, damaged or ahead of the manifest.
//!
//! ```text
//! header   128 bytes, see `Header`
//! buckets  (2^k + 1) u64 LE: the first entry of each bucket; a bucket is
//!          the entries whose hash starts with the same k bits
//! filter   64-byte blocks, 10 bits per code: which hash prefixes the
//!          table has. An entry's block follows from its prefix in the
//!          order of the entries, so the filter too is written front to back
//! entries  16 bytes per code, sorted: the first 8 bytes of the hash as a
//!          big-endian number, then `offset << 24 | length` in `code.dat`,
//!          both stored as u64 LE
//! ```
//!
//! A flush asks for every code it is about to write whether the files hold
//! it, and nearly every answer is no. The filter gives that answer from one
//! cache line, so those questions leave the entries alone: the entries stay
//! cold and the kernel can drop them.

use super::super::mmap::{fadvise_dontneed, Mmap};
use super::corrupt;
use super::file::sync_dir;
use crate::db_impl::error::Error;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// The saved table, in the store directory.
pub(super) const FILE: &str = "code.map";

const MAGIC: &[u8; 8] = b"LFCMAP01";
const HEADER: usize = 128;
const ENTRY: usize = 16;
/// Bytes of a filter block: a cache line.
const BLOCK: usize = 64;
const FILTER_BITS_PER_CODE: u64 = 10;
const FILTER_PROBES: u32 = 7;
/// About how many entries share a bucket: half a page of them.
const BUCKET_ENTRIES: u64 = 128;
/// Bytes read or written at once: a whole number of entries.
const IO_BYTES: usize = 1 << 20;
/// Bytes written before they are synced and dropped from the kernel's
/// cache.
const WRITE_SYNC_BYTES: u64 = 32 << 20;

/// A merge starts once this many codes were written after the saved
/// table...
pub(super) const MERGE_MIN: usize = if cfg!(test) { 4 } else { 1 << 20 };
/// ...and as many as this share of it. Each merge writes the whole table
/// again, so a table that grows is written about `MERGE_SHARE` times over
/// while it doubles, and the codes on the heap are about a `MERGE_SHARE`th
/// of it.
pub(super) const MERGE_SHARE: u64 = 32;

/// Told the bytes just read from the device or written to it, by whoever
/// reads or writes a table; it waits as long as they should, and has them
/// give up with the error it returns.
pub(super) type Pace<'a> = &'a dyn Fn(u64) -> Result<(), Error>;

/// Nothing else wants the device.
pub(super) const UNPACED: Pace<'static> = &|_| Ok(());

/// A table of at most this many entries is sorted at once when it is built
/// from `code.idx`; a larger one in parts of about this many.
const SORT_ENTRIES: u64 = if cfg!(test) { 16 } else { 4 << 20 };
const MAX_PARTS: u64 = 4096;

/// The first 8 bytes of a hash as a big-endian number, and where the code
/// is in `code.dat` (`offset << 24 | length`).
pub(super) type Entry = (u64, u64);

/// Bytes of a record of `code.idx`.
pub(super) const RECORD: usize = 44;
/// The last record of `code.idx` a table has, as it is there.
pub(super) type Last = [u8; RECORD];

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A name no other writer of this directory has, ending in `.tmp`: what an
/// interrupted write leaves is removed when the store opens.
fn tmp_path(dir: &Path, what: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{FILE}.{}-{seq}{what}.tmp", std::process::id()))
}

#[inline]
fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ (x >> 33)
}

/// The bits of its filter block that stand for the hash prefix `p`.
#[inline]
fn filter_bits(p: u64) -> impl Iterator<Item = usize> {
    let h = mix(p);
    (0..FILTER_PROBES).map(move |i| ((h >> (9 * i)) & 511) as usize)
}

/// The sizes of a table's parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    count: u64,
    /// The first bits of the hash that name a bucket.
    bucket_bits: u32,
    filter_blocks: u64,
}

impl Layout {
    fn for_count(count: u64) -> Self {
        let buckets = count.div_ceil(BUCKET_ENTRIES).max(1).next_power_of_two();
        Self {
            count,
            bucket_bits: buckets.trailing_zeros(),
            filter_blocks: (count * FILTER_BITS_PER_CODE).div_ceil(BLOCK as u64 * 8),
        }
    }

    fn buckets(&self) -> u64 {
        1 << self.bucket_bits
    }

    fn buckets_off(&self) -> u64 {
        HEADER as u64
    }

    fn buckets_len(&self) -> u64 {
        (self.buckets() + 1) * 8
    }

    fn filter_off(&self) -> u64 {
        (self.buckets_off() + self.buckets_len()).next_multiple_of(BLOCK as u64)
    }

    fn filter_len(&self) -> u64 {
        self.filter_blocks * BLOCK as u64
    }

    fn entries_off(&self) -> u64 {
        self.filter_off() + self.filter_len()
    }

    fn entries_len(&self) -> u64 {
        self.count * ENTRY as u64
    }

    fn file_len(&self) -> u64 {
        self.entries_off() + self.entries_len()
    }

    #[inline]
    fn bucket_of(&self, p: u64) -> u64 {
        if self.bucket_bits == 0 {
            0
        } else {
            p >> (64 - self.bucket_bits)
        }
    }

    /// The filter block of `p`: it grows with `p`, as the entries do.
    #[inline]
    fn block_of(&self, p: u64) -> u64 {
        ((p as u128 * self.filter_blocks as u128) >> 64) as u64
    }
}

/// The head of the file.
///
/// ```text
///   0  magic "LFCMAP01"
///   8  count u64: the table has the first `count` records of code.idx
///  16  bucket bits u32
///  24  filter blocks u64
///  32  crc32 of the buckets, of the filter, of the entries: u32 each
///  44  the last of those records, as it is in code.idx
/// 124  crc32 of the 124 bytes before it
/// ```
struct Header {
    layout: Layout,
    crcs: [u32; 3],
    last: Last,
}

impl Header {
    fn encode(&self) -> [u8; HEADER] {
        let mut h = [0u8; HEADER];
        h[..8].copy_from_slice(MAGIC);
        h[8..16].copy_from_slice(&self.layout.count.to_le_bytes());
        h[16..20].copy_from_slice(&self.layout.bucket_bits.to_le_bytes());
        h[24..32].copy_from_slice(&self.layout.filter_blocks.to_le_bytes());
        for (i, crc) in self.crcs.iter().enumerate() {
            h[32 + 4 * i..36 + 4 * i].copy_from_slice(&crc.to_le_bytes());
        }
        h[44..44 + RECORD].copy_from_slice(&self.last);
        let crc = crc32fast::hash(&h[..HEADER - 4]);
        h[HEADER - 4..].copy_from_slice(&crc.to_le_bytes());
        h
    }

    fn decode(h: &[u8; HEADER]) -> Result<Self, Error> {
        let u32_at = |at: usize| u32::from_le_bytes(h[at..at + 4].try_into().unwrap());
        let u64_at = |at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
        if h[..8] != MAGIC[..] {
            return Err(corrupt("not an archive v4 code table"));
        }
        if crc32fast::hash(&h[..HEADER - 4]) != u32_at(HEADER - 4) {
            return Err(corrupt("archive v4 code table header fails its checksum"));
        }
        let layout = Layout {
            count: u64_at(8),
            bucket_bits: u32_at(16),
            filter_blocks: u64_at(24),
        };
        // What the sizes are computed from must not overflow them.
        if layout.count > 1 << 40 || layout.bucket_bits > 40 || layout.filter_blocks > 1 << 40 {
            return Err(corrupt("archive v4 code table header has impossible sizes"));
        }
        Ok(Self {
            layout,
            crcs: [u32_at(32), u32_at(36), u32_at(40)],
            last: h[44..44 + RECORD].try_into().unwrap(),
        })
    }
}

/// One of the three parts of the file while it is written: each is filled
/// front to back, the three side by side.
struct Section {
    at: u64,
    end: u64,
    buf: Vec<u8>,
    crc: crc32fast::Hasher,
}

impl Section {
    fn new(at: u64, len: u64) -> Self {
        Self {
            at,
            end: at + len,
            buf: Vec::new(),
            crc: crc32fast::Hasher::new(),
        }
    }

    fn flush(&mut self, file: &File) -> Result<u64, Error> {
        let n = self.buf.len() as u64;
        if n == 0 {
            return Ok(0);
        }
        if self.at + n > self.end {
            return Err(corrupt("archive v4 code table part is longer than planned"));
        }
        file.write_all_at(&self.buf, self.at)?;
        self.crc.update(&self.buf);
        self.at += n;
        self.buf.clear();
        Ok(n)
    }
}

/// Writes a table of `count` entries, given in order, to a file of its own
/// that takes the place of [`FILE`] when it is complete.
struct Writer<'a> {
    file: File,
    tmp: PathBuf,
    dir: PathBuf,
    layout: Layout,
    last: Last,
    buckets: Section,
    filter: Section,
    entries: Section,
    pushed: u64,
    prev: Option<Entry>,
    /// The buckets whose first entry is written.
    next_bucket: u64,
    /// The filter block being filled, and which one it is.
    block: [u8; BLOCK],
    block_no: u64,
    unsynced: u64,
    pace: Pace<'a>,
    done: bool,
}

impl<'a> Writer<'a> {
    fn create(dir: &Path, count: u64, last: Last, pace: Pace<'a>) -> Result<Self, Error> {
        let layout = Layout::for_count(count);
        let tmp = tmp_path(dir, "");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        let writer = Self {
            file,
            tmp,
            dir: dir.to_path_buf(),
            layout,
            last,
            buckets: Section::new(layout.buckets_off(), layout.buckets_len()),
            filter: Section::new(layout.filter_off(), layout.filter_len()),
            entries: Section::new(layout.entries_off(), layout.entries_len()),
            pushed: 0,
            prev: None,
            next_bucket: 0,
            block: [0; BLOCK],
            block_no: 0,
            unsynced: 0,
            pace,
            done: false,
        };
        // The gap before the filter is never written.
        writer.file.set_len(layout.file_len())?;
        Ok(writer)
    }

    fn flush(&mut self) -> Result<(), Error> {
        let mut written = self.buckets.flush(&self.file)?;
        written += self.filter.flush(&self.file)?;
        written += self.entries.flush(&self.file)?;
        self.unsynced += written;
        if self.unsynced >= WRITE_SYNC_BYTES {
            self.file.sync_data()?;
            fadvise_dontneed(&self.file);
            self.unsynced = 0;
        }
        (self.pace)(written)
    }

    /// The filter block being filled is complete: it goes out, and so do
    /// the empty ones before block `next`, which is filled from now on.
    fn end_block(&mut self, next: u64) -> Result<(), Error> {
        let Some(mut empty) = next.checked_sub(self.block_no + 1) else {
            return Err(corrupt("archive v4 code table filter written out of order"));
        };
        self.filter.buf.extend_from_slice(&self.block);
        self.block = [0; BLOCK];
        self.block_no = next;
        while empty > 0 {
            let n = empty.min((IO_BYTES / BLOCK) as u64);
            let len = self.filter.buf.len() + n as usize * BLOCK;
            self.filter.buf.resize(len, 0);
            empty -= n;
            if self.filter.buf.len() >= IO_BYTES {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn push(&mut self, e: Entry) -> Result<(), Error> {
        if self.pushed >= self.layout.count || self.prev.is_some_and(|prev| e < prev) {
            return Err(corrupt(
                "archive v4 code table written out of order or past its length",
            ));
        }
        let bucket = self.layout.bucket_of(e.0);
        while self.next_bucket <= bucket {
            self.buckets
                .buf
                .extend_from_slice(&self.pushed.to_le_bytes());
            self.next_bucket += 1;
        }
        let block = self.layout.block_of(e.0);
        if block != self.block_no {
            self.end_block(block)?;
        }
        for bit in filter_bits(e.0) {
            self.block[bit >> 3] |= 1 << (bit & 7);
        }
        self.entries.buf.extend_from_slice(&e.0.to_le_bytes());
        self.entries.buf.extend_from_slice(&e.1.to_le_bytes());
        self.pushed += 1;
        self.prev = Some(e);
        if self.entries.buf.len() >= IO_BYTES
            || self.buckets.buf.len() >= IO_BYTES
            || self.filter.buf.len() >= IO_BYTES
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Every entry was given: complete the file, put it in the place of
    /// [`FILE`] and map it.
    fn finish(mut self) -> Result<Map, Error> {
        if self.pushed != self.layout.count {
            return Err(corrupt(format!(
                "archive v4 code table of {} entries was given {}",
                self.layout.count, self.pushed
            )));
        }
        while self.next_bucket <= self.layout.buckets() {
            self.buckets
                .buf
                .extend_from_slice(&self.pushed.to_le_bytes());
            self.next_bucket += 1;
        }
        if self.layout.filter_blocks > 0 {
            self.end_block(self.layout.filter_blocks)?;
        }
        self.flush()?;
        for part in [&self.buckets, &self.filter, &self.entries] {
            if part.at != part.end {
                return Err(corrupt(
                    "archive v4 code table part is shorter than planned",
                ));
            }
        }
        let header = Header {
            layout: self.layout,
            crcs: [
                self.buckets.crc.clone().finalize(),
                self.filter.crc.clone().finalize(),
                self.entries.crc.clone().finalize(),
            ],
            last: self.last,
        };
        self.file.write_all_at(&header.encode(), 0)?;
        self.file.sync_all()?;
        // Written front to back, not as lookups will read it...
        fadvise_dontneed(&self.file);
        // ...but for the part every lookup reads.
        warm(&self.file, &self.layout, self.pace)?;
        std::fs::rename(&self.tmp, self.dir.join(FILE))?;
        self.done = true;
        sync_dir(&self.dir)?;
        // By its descriptor, not its name: another table may take the name.
        Map::of(self.file.try_clone()?, &header)
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

/// Read the buckets and the filter into the kernel's cache: every lookup
/// reads them, and one page at a time they would come in slowly.
fn warm(file: &File, layout: &Layout, pace: Pace) -> Result<(), Error> {
    let mut buf = vec![0u8; IO_BYTES];
    let mut at = layout.buckets_off();
    let end = layout.entries_off();
    while at < end {
        let n = (end - at).min(buf.len() as u64) as usize;
        file.read_exact_at(&mut buf[..n], at)?;
        at += n as u64;
        pace(n as u64)?;
    }
    Ok(())
}

fn crc_of(file: &File, mut at: u64, len: u64, buf: &mut [u8]) -> Result<u32, Error> {
    let end = at + len;
    let mut crc = crc32fast::Hasher::new();
    while at < end {
        let n = (end - at).min(buf.len() as u64) as usize;
        file.read_exact_at(&mut buf[..n], at)?;
        crc.update(&buf[..n]);
        at += n as u64;
    }
    Ok(crc.finalize())
}

/// The saved table, mapped.
pub(super) struct Map {
    /// For a merge, which reads the entries front to back. `None`: there is
    /// no file, and no entry.
    file: Option<File>,
    map: Mmap,
    layout: Layout,
    buckets_off: u64,
    filter_off: u64,
    entries_off: u64,
    /// Checksum of the entries. The file was found to have it when it was
    /// opened, or was written with it; a merge, which copies the entries
    /// to the next file, looks again.
    entries_crc: u32,
    last: Last,
}

impl Map {
    /// The table of an archive that has saved none.
    pub(super) fn empty() -> Self {
        let layout = Layout::for_count(0);
        Self {
            file: None,
            map: Mmap::empty(),
            layout,
            buckets_off: layout.buckets_off(),
            filter_off: layout.filter_off(),
            entries_off: layout.entries_off(),
            entries_crc: 0,
            last: [0; RECORD],
        }
    }

    fn of(file: File, header: &Header) -> Result<Self, Error> {
        let layout = header.layout;
        let map = Mmap::open_file(&file, layout.file_len() as usize, true)?;
        Ok(Self {
            file: Some(file),
            map,
            layout,
            buckets_off: layout.buckets_off(),
            filter_off: layout.filter_off(),
            entries_off: layout.entries_off(),
            entries_crc: header.crcs[2],
            last: header.last,
        })
    }

    /// The table saved at `path`, all of it read once against its
    /// checksums; `None` when there is no such file.
    pub(super) fn open(path: &Path) -> Result<Option<Self>, Error> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut head = [0u8; HEADER];
        file.read_exact_at(&mut head, 0)?;
        let header = Header::decode(&head)?;
        let layout = header.layout;
        if file.metadata()?.len() != layout.file_len() {
            return Err(corrupt(
                "archive v4 code table is not as long as its header says",
            ));
        }
        let failed = || corrupt("archive v4 code table fails its checksum");
        let mut buf = vec![0u8; IO_BYTES];
        // The entries first, and out of the kernel's cache again: they are
        // read front to back here, not as lookups will read them. The
        // buckets and the filter, which every lookup reads, stay in it.
        if crc_of(&file, layout.entries_off(), layout.entries_len(), &mut buf)? != header.crcs[2] {
            return Err(failed());
        }
        fadvise_dontneed(&file);
        if crc_of(&file, layout.buckets_off(), layout.buckets_len(), &mut buf)? != header.crcs[0]
            || crc_of(&file, layout.filter_off(), layout.filter_len(), &mut buf)? != header.crcs[1]
        {
            return Err(failed());
        }
        Self::of(file, &header).map(Some)
    }

    /// Codes in the table: the first so many records of `code.idx`.
    pub(super) fn count(&self) -> u64 {
        self.layout.count
    }

    /// The last of those records, as it is in `code.idx`.
    pub(super) fn last(&self) -> &Last {
        &self.last
    }

    /// Bytes of the file.
    pub(super) fn file_bytes(&self) -> u64 {
        if self.file.is_some() {
            self.layout.file_len()
        } else {
            0
        }
    }

    /// Bytes of it that every lookup reads, so that they are in memory at
    /// all times: the buckets and the filter.
    pub(super) fn hot_bytes(&self) -> u64 {
        if self.file.is_some() {
            self.layout.buckets_len() + self.layout.filter_len()
        } else {
            0
        }
    }

    #[inline]
    fn word(&self, at: u64) -> u64 {
        let at = at as usize;
        u64::from_le_bytes(self.map.as_slice()[at..at + 8].try_into().unwrap())
    }

    #[inline]
    fn entry(&self, i: u64) -> Entry {
        let at = self.entries_off + i * ENTRY as u64;
        (self.word(at), self.word(at + 8))
    }

    /// Whether the table may have the hash prefix `p`; it has not when this
    /// says so.
    #[inline]
    fn may_have(&self, p: u64) -> bool {
        if self.layout.filter_blocks == 0 {
            return false;
        }
        let at = (self.filter_off + self.layout.block_of(p) * BLOCK as u64) as usize;
        let block = &self.map.as_slice()[at..at + BLOCK];
        filter_bits(p).all(|bit| block[bit >> 3] & (1 << (bit & 7)) != 0)
    }

    /// Give `found` the place of every code whose hash begins with `p`.
    pub(super) fn find(&self, p: u64, found: &mut impl FnMut(u64)) {
        if !self.may_have(p) {
            return;
        }
        let bucket = self.buckets_off + self.layout.bucket_of(p) * 8;
        // The file passed its checksums, or was just written; a bucket past
        // the entries would still be no reason to read past them.
        let hi = self.word(bucket + 8).min(self.layout.count);
        let mut lo = self.word(bucket).min(hi);
        let mut end = hi;
        while lo < end {
            let mid = lo + (end - lo) / 2;
            if self.entry(mid).0 < p {
                lo = mid + 1;
            } else {
                end = mid;
            }
        }
        while lo < hi {
            let (prefix, place) = self.entry(lo);
            if prefix != p {
                break;
            }
            found(place);
            lo += 1;
        }
    }

    /// The entries in order, read from the file and not through the
    /// mapping: front to back, which the kernel reads ahead.
    fn entries<'a>(&'a self, pace: Pace<'a>) -> Entries<'a> {
        Entries {
            file: self.file.as_ref(),
            at: self.entries_off,
            end: self.entries_off + self.layout.entries_len(),
            buf: Vec::new(),
            pos: 0,
            prev: (0, 0),
            crc: crc32fast::Hasher::new(),
            want: self.entries_crc,
            damaged: false,
            pace,
        }
    }
}

struct Entries<'a> {
    file: Option<&'a File>,
    at: u64,
    end: u64,
    buf: Vec<u8>,
    pos: usize,
    prev: Entry,
    crc: crc32fast::Hasher,
    want: u32,
    /// The file cannot be read, or not as it was written: an error of
    /// [`Self::next`] is for that, and not for the pace.
    damaged: bool,
    pace: Pace<'a>,
}

impl Entries<'_> {
    /// The next entry; `None` after the last, when all of them together
    /// have the checksum they were written with.
    fn next(&mut self) -> Result<Option<Entry>, Error> {
        if self.pos == self.buf.len() {
            let Some(file) = self.file else {
                return Ok(None);
            };
            if self.at >= self.end {
                if self.crc.clone().finalize() != self.want {
                    return Err(self.damage("fails its checksum"));
                }
                return Ok(None);
            }
            let n = (self.end - self.at).min(IO_BYTES as u64) as usize;
            self.buf.resize(n, 0);
            if let Err(e) = file.read_exact_at(&mut self.buf, self.at) {
                return Err(self.damage(&format!("cannot be read: {e}")));
            }
            self.crc.update(&self.buf);
            self.at += n as u64;
            self.pos = 0;
            (self.pace)(n as u64)?;
        }
        let e = &self.buf[self.pos..self.pos + ENTRY];
        self.pos += ENTRY;
        let e = (
            u64::from_le_bytes(e[..8].try_into().unwrap()),
            u64::from_le_bytes(e[8..].try_into().unwrap()),
        );
        // Else the table written from them would be out of order, which is
        // taken for a fault of the writer.
        if e < self.prev {
            return Err(self.damage("is out of order"));
        }
        self.prev = e;
        Ok(Some(e))
    }

    fn damage(&mut self, what: &str) -> Error {
        self.damaged = true;
        corrupt(format!("archive v4 code table {what}"))
    }
}

/// What became of a merge.
pub(super) enum Merged {
    Saved(Map),
    /// The old table is not what was written, for this reason. Nothing was
    /// saved: the next would have the damage, and a checksum that says it
    /// has none.
    Damaged(Error),
}

/// Write the table of `old` and the `added` entries of `add`, which come in
/// order, in the place of [`FILE`], and map it. `last` is the last record
/// of `code.idx` it then has.
pub(super) fn merge(
    dir: &Path,
    old: &Map,
    add: impl Iterator<Item = Entry>,
    added: u64,
    last: Last,
    pace: Pace,
) -> Result<Merged, Error> {
    let mut writer = Writer::create(dir, old.count() + added, last, pace)?;
    let mut olds = old.entries(pace);
    let merged = merge_into(&mut writer, &mut olds, add);
    if let Some(file) = &old.file {
        fadvise_dontneed(file);
    }
    match merged {
        Ok(()) => writer.finish().map(Merged::Saved),
        Err(e) if olds.damaged => Ok(Merged::Damaged(e)),
        Err(e) => Err(e),
    }
}

fn merge_into(
    writer: &mut Writer,
    olds: &mut Entries,
    mut add: impl Iterator<Item = Entry>,
) -> Result<(), Error> {
    let (mut a, mut b) = (olds.next()?, add.next());
    let mut written = 0u64;
    loop {
        let e = match (a, b) {
            (None, None) => return Ok(()),
            (Some(x), Some(y)) if y < x => {
                b = add.next();
                y
            }
            (Some(x), _) => {
                a = olds.next()?;
                x
            }
            (None, Some(y)) => {
                b = add.next();
                y
            }
        };
        writer.push(e)?;
        written += 1;
        // What was read of the old file front to back is not what lookups
        // want of it; the pages they have mapped stay.
        if written & 0x1f_ffff == 0 {
            if let Some(file) = olds.file {
                fadvise_dontneed(file);
            }
        }
    }
}

/// Files of entries not sorted yet, removed when the build ends.
struct PartFiles(Vec<PathBuf>);

impl Drop for PartFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Builds the table from entries in any order (those of `code.idx`) in
/// bounded memory: a table too large to sort at once is first split into
/// files by the first bits of the hash, and each of those is sorted.
pub(super) struct Builder<'a> {
    writer: Writer<'a>,
    count: u64,
    added: u64,
    all: Vec<Entry>,
    parts: Vec<BufWriter<File>>,
    part_bits: u32,
    files: PartFiles,
    pace: Pace<'a>,
    /// Bytes written to the parts that `pace` was not told of yet.
    untold: u64,
}

impl<'a> Builder<'a> {
    /// For a table of `count` entries; `last` as for [`merge`].
    pub(super) fn new(dir: &Path, count: u64, last: Last, pace: Pace<'a>) -> Result<Self, Error> {
        let writer = Writer::create(dir, count, last, pace)?;
        let mut parts = Vec::new();
        let mut files = PartFiles(Vec::new());
        let mut part_bits = 0;
        if count > SORT_ENTRIES {
            let n = count
                .div_ceil(SORT_ENTRIES)
                .next_power_of_two()
                .min(MAX_PARTS);
            part_bits = n.trailing_zeros();
            for i in 0..n {
                let path = tmp_path(dir, &format!(".part{i}"));
                let file = File::create(&path)?;
                files.0.push(path);
                parts.push(BufWriter::with_capacity(64 << 10, file));
            }
        }
        Ok(Self {
            writer,
            count,
            added: 0,
            all: Vec::new(),
            parts,
            part_bits,
            files,
            pace,
            untold: 0,
        })
    }

    pub(super) fn add(&mut self, e: Entry) -> Result<(), Error> {
        self.added += 1;
        if self.parts.is_empty() {
            self.all.push(e);
            return Ok(());
        }
        let out = &mut self.parts[(e.0 >> (64 - self.part_bits)) as usize];
        out.write_all(&e.0.to_le_bytes())?;
        out.write_all(&e.1.to_le_bytes())?;
        self.untold += ENTRY as u64;
        if self.untold >= IO_BYTES as u64 {
            (self.pace)(std::mem::take(&mut self.untold))?;
        }
        Ok(())
    }

    /// Every entry was added: write the table, put it in the place of
    /// [`FILE`] and map it.
    pub(super) fn finish(self) -> Result<Map, Error> {
        let Self {
            mut writer,
            count,
            added,
            mut all,
            parts,
            files,
            pace,
            untold,
            ..
        } = self;
        if added != count {
            return Err(corrupt(format!(
                "archive v4 code table of {count} entries was given {added}"
            )));
        }
        if parts.is_empty() {
            all.sort_unstable();
            for &e in &all {
                writer.push(e)?;
            }
            return writer.finish();
        }
        pace(untold)?;
        // The parts are in the order of the first bits of the hash.
        for (mut out, path) in parts.into_iter().zip(&files.0) {
            out.flush()?;
            drop(out);
            let raw = std::fs::read(path)?;
            let _ = std::fs::remove_file(path);
            pace(raw.len() as u64)?;
            all.clear();
            all.extend(raw.chunks_exact(ENTRY).map(|e| {
                (
                    u64::from_le_bytes(e[..8].try_into().unwrap()),
                    u64::from_le_bytes(e[8..].try_into().unwrap()),
                )
            }));
            drop(raw);
            all.sort_unstable();
            for &e in &all {
                writer.push(e)?;
            }
        }
        writer.finish()
    }
}

/// The entries that are not in the saved table: sorted runs, each at least
/// twice as long as the one after it, so there are few and an entry is
/// copied few times. A run is never changed, and a copy of the runs shares
/// them.
#[derive(Clone, Default)]
pub(super) struct Runs {
    runs: Vec<Arc<Vec<Entry>>>,
    len: usize,
}

impl Runs {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn into_runs(self) -> Vec<Arc<Vec<Entry>>> {
        self.runs
    }

    /// Add the entries of `batch`, which is sorted.
    pub(super) fn push(&mut self, mut batch: Arc<Vec<Entry>>) {
        if batch.is_empty() {
            return;
        }
        self.len += batch.len();
        while self
            .runs
            .last()
            .is_some_and(|last| last.len() < 2 * batch.len())
        {
            let last = self.runs.pop().unwrap();
            batch = Arc::new(merge_runs(&last, &batch));
        }
        self.runs.push(batch);
    }

    /// As [`Map::find`].
    pub(super) fn find(&self, p: u64, found: &mut impl FnMut(u64)) {
        for run in &self.runs {
            let from = run.partition_point(|e| e.0 < p);
            for e in &run[from..] {
                if e.0 != p {
                    break;
                }
                found(e.1);
            }
        }
    }

    /// Every entry, in order.
    pub(super) fn sorted(&self) -> impl Iterator<Item = Entry> + '_ {
        let mut at = vec![0usize; self.runs.len()];
        std::iter::from_fn(move || {
            // The runs are few: the least of their heads is found by
            // looking at each.
            let mut least: Option<(usize, Entry)> = None;
            for (i, run) in self.runs.iter().enumerate() {
                if let Some(&e) = run.get(at[i]) {
                    if least.is_none_or(|(_, l)| e < l) {
                        least = Some((i, e));
                    }
                }
            }
            let (i, e) = least?;
            at[i] += 1;
            Some(e)
        })
    }
}

fn merge_runs(a: &[Entry], b: &[Entry]) -> Vec<Entry> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if b[j] < a[i] {
            out.push(b[j]);
            j += 1;
        } else {
            out.push(a[i]);
            i += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("leafage-v4-codemap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `n` entries with hash prefixes spread over all of them, as hashes
    /// are, and a pair that shares its prefix every 50.
    fn sample(n: u64, seed: u64) -> Vec<Entry> {
        (0..n)
            .map(|i| {
                let of = if i % 50 == 49 { i - 1 } else { i };
                (mix(of.wrapping_add(seed << 32)), (i + 1) << 24 | 40)
            })
            .collect()
    }

    fn sorted(mut entries: Vec<Entry>) -> Vec<Entry> {
        entries.sort_unstable();
        entries
    }

    fn write(dir: &Path, entries: &[Entry]) -> Map {
        let mut writer = Writer::create(dir, entries.len() as u64, [3; RECORD], UNPACED).unwrap();
        for &e in entries {
            writer.push(e).unwrap();
        }
        writer.finish().unwrap()
    }

    fn all_of(map: &Map) -> Vec<Entry> {
        let mut out = Vec::new();
        let mut entries = map.entries(UNPACED);
        while let Some(e) = entries.next().unwrap() {
            out.push(e);
        }
        out
    }

    fn saved(merged: Result<Merged, Error>) -> Map {
        match merged.unwrap() {
            Merged::Saved(map) => map,
            Merged::Damaged(e) => panic!("{e}"),
        }
    }

    fn places(map: &Map, p: u64) -> Vec<u64> {
        let mut out = Vec::new();
        map.find(p, &mut |place| out.push(place));
        out
    }

    fn files(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    /// Every entry is found, with the others of its prefix and no more; a
    /// prefix the table has not is not, and the filter says so for most.
    fn check(map: &Map, entries: &[Entry]) {
        assert_eq!(map.count(), entries.len() as u64);
        assert_eq!(all_of(map), entries);
        for &(p, _) in entries {
            let want: Vec<u64> = entries.iter().filter(|e| e.0 == p).map(|e| e.1).collect();
            assert_eq!(places(map, p), want, "prefix {p:x}");
        }
        let mut passed = 0;
        for i in 0..2000u64 {
            let p = mix(i | 1 << 60);
            if entries.iter().any(|e| e.0 == p) {
                continue;
            }
            assert!(places(map, p).is_empty());
            passed += map.may_have(p) as u32;
        }
        if entries.len() >= 100 {
            assert!(
                passed < 200,
                "the filter passed {passed} of 2000 absent prefixes"
            );
        }
    }

    #[test]
    fn a_table_is_written_mapped_and_reopened() {
        let dir = dir("round-trip");
        for n in [1u64, 2, 127, 128, 129, 1000, 5000] {
            let entries = sorted(sample(n, n));
            let map = write(&dir, &entries);
            check(&map, &entries);
            assert_eq!(*map.last(), [3; RECORD]);
            drop(map);
            let map = Map::open(&dir.join(FILE)).unwrap().expect("saved");
            check(&map, &entries);
            assert_eq!(*map.last(), [3; RECORD]);
            let layout = Layout::for_count(n);
            assert_eq!(map.file_bytes(), layout.file_len());
            assert_eq!(map.hot_bytes(), layout.buckets_len() + layout.filter_len());
            assert!(map.hot_bytes() < map.file_bytes());
        }
        // Nothing but the table is left in the directory.
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(FILE)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Entries whose prefixes are all in one bucket and one filter block,
    /// which hashes are not: slower to find, and found.
    #[test]
    fn prefixes_that_are_not_spread_are_found_too() {
        let dir = dir("skewed");
        let entries: Vec<Entry> = (0..3000u64).map(|i| (i / 2, (i + 1) << 24 | 33)).collect();
        let map = write(&dir, &entries);
        assert_eq!(all_of(&map), entries);
        for i in 0..1500u64 {
            assert_eq!(
                places(&map, i),
                [(2 * i + 1) << 24 | 33, (2 * i + 2) << 24 | 33]
            );
        }
        assert!(places(&map, 1500).is_empty());
        assert!(places(&map, u64::MAX).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_table_has_nothing() {
        let map = Map::empty();
        assert_eq!((map.count(), map.file_bytes(), map.hot_bytes()), (0, 0, 0));
        assert!(places(&map, 0).is_empty() && places(&map, u64::MAX).is_empty());
        assert!(all_of(&map).is_empty());
        let dir = dir("none");
        assert!(Map::open(&dir.join(FILE)).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn entries_out_of_order_or_too_many_are_refused() {
        let dir = dir("order");
        let mut writer = Writer::create(&dir, 2, [0; RECORD], UNPACED).unwrap();
        writer.push((5, 1)).unwrap();
        assert!(writer.push((4, 1)).is_err());
        drop(writer);
        let mut writer = Writer::create(&dir, 1, [0; RECORD], UNPACED).unwrap();
        writer.push((5, 1)).unwrap();
        assert!(writer.push((6, 1)).is_err());
        drop(writer);
        let mut writer = Writer::create(&dir, 2, [0; RECORD], UNPACED).unwrap();
        writer.push((5, 1)).unwrap();
        assert!(writer.finish().is_err());
        // A write that fails leaves no file.
        assert_eq!(files(&dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_merge_gives_the_table_of_all_the_entries() {
        let dir = dir("merge");
        let none = [0; RECORD];
        let first = sorted(sample(700, 1));
        let mut all = first.clone();
        let mut map = write(&dir, &first);
        for (round, n) in [1u64, 300, 0, 2000].into_iter().enumerate() {
            let more = sorted(sample(n, 10 + round as u64));
            all = sorted(all.into_iter().chain(more.iter().copied()).collect());
            let last = [round as u8; RECORD];
            map = saved(merge(&dir, &map, more.iter().copied(), n, last, UNPACED));
            check(&map, &all);
            assert_eq!(*map.last(), last);
        }
        // From no table at all, too.
        let empty = Map::empty();
        let map = saved(merge(
            &dir,
            &empty,
            first.iter().copied(),
            700,
            none,
            UNPACED,
        ));
        check(&map, &first);
        // More or fewer entries than were promised: no table.
        assert!(merge(&dir, &map, first.iter().copied(), 699, none, UNPACED).is_err());
        assert!(merge(&dir, &map, first.iter().copied(), 701, none, UNPACED).is_err());
        // One that is stopped, at any of its reads and writes, leaves the
        // table as it was.
        let more = sorted(sample(70_000, 99));
        for stop_at in 0.. {
            let calls = std::cell::Cell::new(0);
            let pace = |_| {
                calls.set(calls.get() + 1);
                if calls.get() > stop_at {
                    return Err(corrupt("stopped"));
                }
                Ok(())
            };
            let dir = self::dir("merge-stopped");
            let map = write(&dir, &first);
            let merged = merge(&dir, &map, more.iter().copied(), 70_000, none, &pace);
            if calls.get() <= stop_at {
                assert_eq!(saved(merged).count(), 70_700);
                assert!(stop_at >= 4, "{stop_at} reads and writes");
                let _ = std::fs::remove_dir_all(&dir);
                break;
            }
            assert!(merged.is_err(), "not taken for damage");
            drop(map);
            check(&Map::open(&dir.join(FILE)).unwrap().unwrap(), &first);
            assert_eq!(files(&dir), 1);
        }
        drop(map);
        let map = Map::open(&dir.join(FILE)).unwrap().expect("saved");
        check(&map, &first);
        assert_eq!(files(&dir), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whoever paces a merge or a build is told of all it reads and writes.
    #[test]
    fn every_read_and_write_is_paced() {
        let dir = dir("paced");
        let (first, more) = (sorted(sample(200_000, 1)), sorted(sample(10_000, 2)));
        let old = write(&dir, &first);
        let told = std::cell::Cell::new(0);
        let pace = |bytes| {
            assert!(bytes <= 3 * IO_BYTES as u64);
            told.set(told.get() + bytes);
            Ok(())
        };
        let add = more.iter().copied();
        drop(saved(merge(&dir, &old, add, 10_000, [0; RECORD], &pace)));
        assert_eq!(told.get(), 200_000 * 16 + written(210_000));
        // A build writes its parts, reads them, and writes the file.
        told.set(0);
        let mut builder = Builder::new(&dir, 900, [0; RECORD], &pace).unwrap();
        assert!(!builder.parts.is_empty());
        for &e in &first[..900] {
            builder.add(e).unwrap();
        }
        drop(builder.finish().unwrap());
        assert_eq!(told.get(), 2 * 900 * 16 + written(900));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What is written to make a file of `count` entries, and read of it to
    /// have the part that every lookup reads in the kernel's cache.
    fn written(count: u64) -> u64 {
        let layout = Layout::for_count(count);
        layout.buckets_len()
            + layout.filter_len()
            + layout.entries_len()
            + (layout.entries_off() - layout.buckets_off())
    }

    /// A merge copies the entries of the old table: one that is damaged
    /// since it was opened is not copied under a new checksum.
    #[test]
    fn a_merge_finds_damage_of_the_old_table() {
        let dir = dir("merge-damage");
        let (first, more) = (sorted(sample(3000, 2)), sorted(sample(100, 3)));
        let layout = Layout::for_count(3000);
        let entry = |i: u64| layout.entries_off() + i * ENTRY as u64;
        // The lowest bit of a hash prefix, which leaves the order as it
        // is; the highest, which does not; one of a place.
        for (at, bit) in [
            (entry(1500), 0x01),
            (entry(10) + 7, 0x80),
            (entry(2999) + 12, 0x10),
        ] {
            let old = write(&dir, &first);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join(FILE))
                .unwrap();
            let mut b = [0u8; 1];
            file.read_exact_at(&mut b, at).unwrap();
            file.write_all_at(&[b[0] ^ bit], at).unwrap();
            let damaged = std::fs::read(dir.join(FILE)).unwrap();
            let add = more.iter().copied();
            let merged = merge(&dir, &old, add, 100, [0; RECORD], UNPACED);
            assert!(matches!(merged, Ok(Merged::Damaged(_))), "byte {at}");
            assert_eq!(std::fs::read(dir.join(FILE)).unwrap(), damaged);
            assert_eq!(files(&dir), 1);
        }
        // One that is shorter by now cannot be read.
        let old = write(&dir, &first);
        let file = OpenOptions::new().write(true).open(dir.join(FILE)).unwrap();
        file.set_len(layout.file_len() - 16).unwrap();
        let merged = merge(&dir, &old, more.iter().copied(), 100, [0; RECORD], UNPACED);
        assert!(matches!(merged, Ok(Merged::Damaged(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_table_is_built_from_entries_in_any_order() {
        let dir = dir("build");
        // Few enough to sort at once, and enough for parts.
        for n in [1u64, SORT_ENTRIES, SORT_ENTRIES + 1, 900] {
            let entries = sample(n, 5);
            let mut builder = Builder::new(&dir, n, [9; RECORD], UNPACED).unwrap();
            assert_eq!(builder.parts.is_empty(), n <= SORT_ENTRIES);
            for &e in &entries {
                builder.add(e).unwrap();
            }
            let map = builder.finish().unwrap();
            check(&map, &sorted(entries));
            assert_eq!(files(&dir), 1);
        }
        // Not all of them: no table, and nothing left behind but the old.
        let mut builder = Builder::new(&dir, 900, [9; RECORD], UNPACED).unwrap();
        builder.add((1, 2)).unwrap();
        assert!(builder.finish().is_err());
        assert_eq!(files(&dir), 1);
        // Nor when the build is given up.
        drop(Builder::new(&dir, 900, [9; RECORD], UNPACED).unwrap());
        assert_eq!(files(&dir), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damage_is_found_when_the_table_is_opened() {
        let dir = dir("damage");
        let entries = sorted(sample(3000, 2));
        let layout = Layout::for_count(3000);
        let path = dir.join(FILE);
        for at in [
            9,
            50,
            HEADER as u64 - 1,
            layout.buckets_off() + 20,
            layout.filter_off() + 100,
            layout.entries_off() + 1000,
            layout.file_len() - 1,
        ] {
            drop(write(&dir, &entries));
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            let mut b = [0u8; 1];
            file.read_exact_at(&mut b, at).unwrap();
            file.write_all_at(&[b[0] ^ 0x40], at).unwrap();
            assert!(Map::open(&path).is_err(), "byte {at}");
        }
        // Cut short, or longer than it says.
        drop(write(&dir, &entries));
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(layout.file_len() - 16).unwrap();
        assert!(Map::open(&path).is_err());
        file.set_len(layout.file_len() + 16).unwrap();
        assert!(Map::open(&path).is_err());
        file.set_len(10).unwrap();
        assert!(Map::open(&path).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runs_hold_every_entry_in_few_runs() {
        let mut runs = Runs::default();
        assert!(runs.is_empty());
        let mut all = Vec::new();
        for (round, n) in [3u64, 0, 1, 1, 1, 40, 2, 500, 1, 7, 7, 7, 7]
            .into_iter()
            .enumerate()
        {
            let batch = sorted(sample(n, 20 + round as u64));
            all.extend_from_slice(&batch);
            runs.push(Arc::new(batch));
        }
        let all = sorted(all);
        assert_eq!(runs.len(), all.len());
        assert!(!runs.is_empty());
        assert!(runs.runs.len() > 1 && runs.runs.len() <= 6);
        assert!(runs.runs.windows(2).all(|w| w[0].len() >= 2 * w[1].len()));
        assert_eq!(runs.sorted().collect::<Vec<_>>(), all);
        for &(p, _) in &all {
            let mut want: Vec<u64> = all.iter().filter(|e| e.0 == p).map(|e| e.1).collect();
            let mut got = Vec::new();
            runs.find(p, &mut |place| got.push(place));
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want);
        }
        let mut got = Vec::new();
        runs.find(12345, &mut |place| got.push(place));
        assert!(got.is_empty());
        assert_eq!(Runs::default().sorted().count(), 0);
        // A copy shares the runs.
        let copy = runs.clone();
        assert_eq!(copy.len(), runs.len());
        assert!(Arc::ptr_eq(&copy.runs[0], &runs.runs[0]));
        let lens = copy.into_runs().iter().map(|run| run.len()).sum::<usize>();
        assert_eq!(lens, all.len());
    }
}
