//! Block infos and contract code of a schema v4 archive: what is neither an
//! account nor a storage version.
//!
//! Both are append-only files whose valid length the store's manifest
//! records, so they commit with the segments of the same flush. Bytes past
//! that length are leftovers of an interrupted flush and are cut off at
//! open.
//!
//! They are read through the kernel's page cache, unlike page files: they
//! are appended to while they are read, and direct reads do not mix with
//! buffered writes of the same file.
//!
//! Block infos, by number:
//!
//! - `blocks.dat`: chunks of [`BLOCK_CHUNK`] consecutive blocks, each a zstd
//!   frame (with checksum) of `hash 32 | length u32 LE | info` per block. A
//!   block that was never written has a zero hash and no info.
//! - `blocks.off`: where each full chunk is, `offset << 24 | length` as u64
//!   LE. The last chunk is in it once it is full; until then the manifest
//!   says where it is, and the next append writes it again, longer, after
//!   it.
//! - `blocks.pfx`: the first 8 bytes of the hash of each block, at
//!   `(number - first) * 8`: what the index from hash to number is built
//!   from, without reading the chunks. 0: never written.
//! - `blocks.dict`: the zstd dictionary of the chunks, if the manifest says
//!   there is one. It is chosen once, from block infos like those to come;
//!   chunks written before it need none.
//!
//! Code, by hash:
//!
//! - `code.dat`: `hash 32 | zstd frame` per code.
//! - `code.idx`: `hash 32 | offset u64 LE | length u32 LE` per code, in the
//!   order written.
//! - `code.map`, when it is set to be saved: the table lookups go by,
//!   sorted by the first 8 bytes of the hash and read through a mapping;
//!   see [`codemap`]. It is derived from `code.idx`, has its first records,
//!   and is written again by a merge in the background as codes are added.
//!   The codes after those records, and without it all of them, are in
//!   memory, 16 bytes each; an open reads only them from `code.idx`.
//! - `code.dict`: the zstd dictionary of the codes, as `blocks.dict`.
//!   Contracts repeat each other: with it a code takes two thirds of what
//!   it takes alone.

use super::super::mmap::{fadvise_dontneed, Mmap};
use super::codemap::{self, Entry, Map, Merged, Pace, Runs, UNPACED};
use super::corrupt;
use super::file::{
    decompress_frame, decompress_frame_dctx, sync_dir, write_file_synced, Dict,
};
use crate::db_impl::error::Error;
use quick_cache::sync::Cache as QuickCache;
use quick_cache::Weighter;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tracing::{error, info, warn};
use zstd::zstd_safe;

/// Blocks per chunk of `blocks.dat`: about 16 KiB of bsc block infos.
pub(crate) const BLOCK_CHUNK: u64 = 16;
/// zstd level of what is written in bulk; see also [`LEVEL_SLOW`].
pub(crate) const LEVEL: i32 = 3;
/// zstd level of what a node following the chain writes: megabytes a day.
pub(crate) const LEVEL_SLOW: i32 = 19;
/// A chunk or a code is at most this long, compressed...
const MAX_LEN: u64 = (1 << 24) - 1;
/// ...and this long raw.
const MAX_RAW: usize = 1 << 28;
/// And `blocks.dat` at most this long.
const MAX_OFFSET: u64 = (1 << 40) - 1;
/// Bytes of the dictionary of block chunks, and of code.
const BLOCKS_DICT_BYTES: usize = 32 << 10;
#[cfg(not(test))]
const CODE_DICT_BYTES: usize = 1 << 20;
#[cfg(test)]
const CODE_DICT_BYTES: usize = 16 << 10;
/// Codes the files must hold before a dictionary is trained from them, and
/// about how many of them it is trained on.
#[cfg(not(test))]
const CODE_DICT_AFTER: u64 = 20_000;
#[cfg(test)]
const CODE_DICT_AFTER: u64 = 600;
const CODE_DICT_SAMPLES: usize = 8_000;

const BLOCKS_DAT: &str = "blocks.dat";
const BLOCKS_OFF: &str = "blocks.off";
const BLOCKS_PFX: &str = "blocks.pfx";
const BLOCKS_DICT: &str = "blocks.dict";
const CODE_DAT: &str = "code.dat";
const CODE_IDX: &str = "code.idx";
const CODE_DICT: &str = "code.dict";
const CODE_ENTRY: u64 = 44;

fn pack(offset: u64, len: u64) -> Result<u64, Error> {
    if offset > MAX_OFFSET || len > MAX_LEN {
        return Err(Error::UnSupported(format!(
            "archive v4 block or code record of {len} bytes at offset {offset}"
        )));
    }
    Ok(offset << 24 | len)
}

fn unpack(packed: u64) -> (u64, usize) {
    (packed >> 24, (packed & MAX_LEN) as usize)
}

fn open_rw(path: &Path, len: u64) -> Result<File, Error> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let have = file.metadata()?.len();
    if have < len {
        return Err(corrupt(format!(
            "{} has {have} bytes, the manifest says {len}",
            path.display()
        )));
    }
    if have > len {
        file.set_len(len)?;
        file.sync_all()?;
    }
    Ok(file)
}

/// The valid part of the block files, as the manifest records it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlocksMeta {
    /// The first block held, meaningful once `count > 0`.
    pub(crate) first: u64,
    pub(crate) count: u64,
    /// Bytes of `blocks.dat`.
    pub(crate) dat_len: u64,
    /// Where the last chunk is while it is not full; 0 otherwise.
    pub(crate) tail: u64,
    /// Whether chunks are written with the dictionary in `blocks.dict`.
    pub(crate) dict: bool,
}

impl BlocksMeta {
    /// The last block held.
    pub(crate) fn last(&self) -> Option<u64> {
        (self.count > 0).then(|| self.first + self.count - 1)
    }

    fn full_chunks(&self) -> u64 {
        self.count / BLOCK_CHUNK
    }
}

/// One block: its hash and encoded info. A zero hash: never written.
pub(crate) type BlockRec = ([u8; 32], Arc<[u8]>);

fn chunk_bytes(blocks: &[BlockRec]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(blocks.iter().map(|b| 36 + b.1.len()).sum());
    for (hash, info) in blocks {
        raw.extend_from_slice(hash);
        raw.extend_from_slice(&(info.len() as u32).to_le_bytes());
        raw.extend_from_slice(info);
    }
    raw
}

fn decode_chunk(raw: &[u8]) -> Result<Vec<BlockRec>, Error> {
    let bad = || corrupt("malformed archive v4 block chunk");
    let mut out = Vec::with_capacity(BLOCK_CHUNK as usize);
    let mut at = 0usize;
    while at < raw.len() {
        let hash: [u8; 32] = raw.get(at..at + 32).ok_or_else(bad)?.try_into().unwrap();
        let len = u32::from_le_bytes(
            raw.get(at + 32..at + 36)
                .ok_or_else(bad)?
                .try_into()
                .unwrap(),
        ) as usize;
        let info = raw.get(at + 36..at + 36 + len).ok_or_else(bad)?;
        out.push((hash, Arc::from(info)));
        at += 36 + len;
    }
    Ok(out)
}

/// A compressor of frames with a checksum, for `dict` if it is not empty.
fn compressor(level: i32, dict: &Dict) -> Result<zstd::bulk::Compressor<'static>, Error> {
    let mut comp = if dict.raw.is_empty() {
        zstd::bulk::Compressor::new(level)?
    } else {
        zstd::bulk::Compressor::with_dictionary(level, &dict.raw)?
    };
    comp.set_parameter(zstd_safe::CParameter::ChecksumFlag(true))?;
    Ok(comp)
}

/// Train a dictionary of at most `bytes` on `samples`; empty when there is
/// too little to learn from.
pub(crate) fn train_dict(samples: &[&[u8]], bytes: usize) -> Vec<u8> {
    let total: usize = samples.iter().map(|s| s.len()).sum();
    if samples.len() < 256 || total < 8 * bytes {
        return Vec::new();
    }
    zstd::dict::from_samples(samples, bytes).unwrap_or_default()
}

/// The dictionary `name` of a store: installed by renaming, read at open.
fn write_dict(dir: &Path, name: &str, raw: &[u8]) -> Result<(), Error> {
    let tmp = dir.join(format!("{name}.tmp"));
    write_file_synced(&tmp, raw)?;
    std::fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir)
}

#[derive(Clone, Copy)]
struct ChunkWeighter;

impl Weighter<u64, Arc<Vec<BlockRec>>> for ChunkWeighter {
    fn weight(&self, _: &u64, chunk: &Arc<Vec<BlockRec>>) -> u64 {
        chunk.iter().map(|b| 64 + b.1.len() as u64).sum::<u64>() + 64
    }
}

/// Newly appended chunk offsets remap `blocks.off` once this many accumulate
/// (~512 KiB = 1,048,576 blocks), keeping anonymous heap memory near zero.
const REMAP_CHUNKS: usize = if cfg!(test) { 4 } else { 1 << 16 };

struct BlocksState {
    meta: BlocksMeta,
    /// Read-only mapping of the first `mapped_chunks` entries (`mapped_chunks * 8`
    /// bytes) of `blocks.off`.
    mapped: Mmap,
    mapped_chunks: usize,
    /// Full chunks appended after `mapped_chunks`, not yet covered by `mapped`.
    tail_offsets: Vec<u64>,
    /// Empty while the files have none.
    dict: Arc<Dict>,
}

impl BlocksState {
    #[inline]
    fn full_chunks(&self) -> usize {
        self.mapped_chunks + self.tail_offsets.len()
    }

    #[inline]
    fn offset(&self, chunk: usize) -> Option<u64> {
        if chunk < self.mapped_chunks {
            let at = chunk * 8;
            let bytes = &self.mapped.as_slice()[at..at + 8];
            Some(u64::from_le_bytes(bytes.try_into().unwrap()))
        } else {
            self.tail_offsets.get(chunk - self.mapped_chunks).copied()
        }
    }
}

/// An append to the block files that is written and synced, and not yet
/// part of them: see [`Blocks::publish`].
pub(crate) struct BlocksAppend {
    pub(crate) meta: BlocksMeta,
    offsets: Vec<u64>,
    /// Full chunks kept from before.
    keep: usize,
    /// The dictionary this append brings.
    dict: Option<Arc<Dict>>,
}

/// The block infos of an archive, by number.
pub(crate) struct Blocks {
    dir: PathBuf,
    dat: File,
    off: File,
    pfx: File,
    state: RwLock<BlocksState>,
    cache: QuickCache<u64, Arc<Vec<BlockRec>>, ChunkWeighter>,
}

impl Blocks {
    pub(crate) fn open(dir: &Path, meta: BlocksMeta, cache_bytes: u64) -> Result<Self, Error> {
        let dat = open_rw(&dir.join(BLOCKS_DAT), meta.dat_len)?;
        // Kernel readahead stays on (no FADV_RANDOM, unlike the page files):
        // neighbouring chunks are often read soon after, and on IOPS-bound
        // volumes a few larger reads cost less than many page-sized ones.
        let off = open_rw(&dir.join(BLOCKS_OFF), meta.full_chunks() * 8)?;
        let pfx = open_rw(&dir.join(BLOCKS_PFX), meta.count * 8)?;
        let mapped_chunks = usize::try_from(meta.full_chunks())
            .map_err(|_| Error::UnSupported("archive v4 chunk count overflows usize".into()))?;
        let off_bytes = mapped_chunks.checked_mul(8).ok_or_else(|| {
            Error::UnSupported("archive v4 blocks.off size overflows usize".into())
        })?;
        let mapped = Mmap::open_file(&off, off_bytes, false)?;
        let dict = if meta.dict {
            std::fs::read(dir.join(BLOCKS_DICT))?
        } else {
            Vec::new()
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            dat,
            off,
            pfx,
            state: RwLock::new(BlocksState {
                meta,
                mapped,
                mapped_chunks,
                tail_offsets: Vec::new(),
                dict: Arc::new(Dict::new(0, dict)),
            }),
            cache: QuickCache::with_weighter(
                (cache_bytes / (BLOCK_CHUNK * 1024)).max(64) as usize,
                cache_bytes.max(1 << 20),
                ChunkWeighter,
            ),
        })
    }

    pub(crate) fn meta(&self) -> BlocksMeta {
        self.state.read().unwrap().meta
    }

    /// Heap bytes of the unmapped tail of chunk offsets (`blocks.off` itself is
    /// memory-mapped in the kernel page cache).
    pub(crate) fn mem_bytes(&self) -> u64 {
        self.state.read().unwrap().tail_offsets.capacity() as u64 * 8
    }

    fn read_chunk(&self, packed: u64, dict: &Dict) -> Result<Vec<BlockRec>, Error> {
        let (offset, len) = unpack(packed);
        let mut frame = vec![0u8; len];
        self.dat.read_exact_at(&mut frame, offset)?;
        decode_chunk(&decompress_frame(
            &frame,
            dict,
            MAX_RAW,
            "archive v4 block chunk",
        )?)
    }

    /// The chunk block `number` is in and the block's place in it, if the
    /// files hold the block.
    fn chunk_of(&self, number: u64) -> Result<Option<(Arc<Vec<BlockRec>>, usize)>, Error> {
        let (index, packed, cached, dict) = {
            let st = self.state.read().unwrap();
            let Some(i) = number
                .checked_sub(st.meta.first)
                .filter(|i| *i < st.meta.count)
            else {
                return Ok(None);
            };
            let chunk = i / BLOCK_CHUNK;
            match st.offset(chunk as usize) {
                Some(packed) => (i % BLOCK_CHUNK, packed, Some(chunk), st.dict.clone()),
                // The last chunk changes with every append: not cached.
                None => (i % BLOCK_CHUNK, st.meta.tail, None, st.dict.clone()),
            }
        };
        let chunk = match cached.and_then(|c| self.cache.get(&c)) {
            Some(chunk) => chunk,
            None => {
                let chunk = Arc::new(self.read_chunk(packed, &dict)?);
                if let Some(c) = cached {
                    self.cache.insert(c, chunk.clone());
                }
                chunk
            }
        };
        if chunk.len() <= index as usize {
            return Err(corrupt(format!(
                "archive v4 block chunk lacks block {number}"
            )));
        }
        Ok(Some((chunk, index as usize)))
    }

    /// The hash and info of block `number`; `None` if the files do not hold
    /// it or it was never written.
    pub(crate) fn get(&self, number: u64) -> Result<Option<BlockRec>, Error> {
        Ok(self
            .chunk_of(number)?
            .map(|(chunk, i)| chunk[i].clone())
            .filter(|rec| rec.0 != [0u8; 32]))
    }

    /// The first 8 bytes of the hashes of the blocks in `[from, to)` that
    /// the files hold, in order; 0 for a block never written.
    pub(crate) fn scan_prefixes(
        &self,
        from: u64,
        to: u64,
        f: &mut dyn FnMut(u64, u64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let meta = self.meta();
        let from = from.max(meta.first);
        let to = to.min(meta.first + meta.count);
        let mut buf = vec![0u8; 1 << 20];
        let mut number = from;
        while number < to {
            let n = ((to - number) * 8).min(buf.len() as u64) as usize;
            self.pfx
                .read_exact_at(&mut buf[..n], (number - meta.first) * 8)?;
            for prefix in buf[..n].chunks_exact(8) {
                f(number, u64::from_be_bytes(prefix.try_into().unwrap()))?;
                number += 1;
            }
        }
        Ok(())
    }

    /// A dictionary for files that have none: the chunks written from now
    /// on use it. `infos` are block infos like those to come. As
    /// [`Self::append`], in two steps; `None` when there is too little to
    /// learn from, or the files have one.
    pub(crate) fn train(&self, infos: &[&[u8]]) -> Result<Option<BlocksAppend>, Error> {
        let (meta, keep) = {
            let st = self.state.read().unwrap();
            (st.meta, st.full_chunks())
        };
        if meta.dict {
            return Ok(None);
        }
        let raw = train_dict(infos, BLOCKS_DICT_BYTES);
        if raw.is_empty() {
            return Ok(None);
        }
        write_dict(&self.dir, BLOCKS_DICT, &raw)?;
        Ok(Some(BlocksAppend {
            meta: BlocksMeta { dict: true, ..meta },
            offsets: Vec::new(),
            keep,
            dict: Some(Arc::new(Dict::new(0, raw))),
        }))
    }

    /// Write `blocks`, those after the last one held (or from `first` on in
    /// empty files), compressed at `level`, and sync them. They are part of
    /// the files once the manifest records the result and
    /// [`Self::publish`] has it.
    pub(crate) fn append(
        &self,
        first: u64,
        blocks: &[BlockRec],
        level: i32,
    ) -> Result<BlocksAppend, Error> {
        self.append_parallel(first, blocks, level, 1)
    }

    /// As [`Self::append`], compressing chunks across up to `threads` worker
    /// threads for offline bulk conversion. Online callers use
    /// [`Self::append`] (`threads = 1`).
    pub(crate) fn append_parallel(
        &self,
        first: u64,
        blocks: &[BlockRec],
        level: i32,
        threads: usize,
    ) -> Result<BlocksAppend, Error> {
        let (meta, keep, dict) = {
            let st = self.state.read().unwrap();
            (st.meta, st.full_chunks(), st.dict.clone())
        };
        if blocks.is_empty() {
            return Ok(BlocksAppend {
                meta,
                offsets: Vec::new(),
                keep,
                dict: None,
            });
        }
        if meta.count > 0 && first != meta.first + meta.count {
            return Err(Error::UnSupported(format!(
                "archive v4 holds blocks up to {}, block {first} does not follow",
                meta.first + meta.count - 1
            )));
        }
        // The blocks of the last chunk, if it is not full, come first: it is
        // written again with what follows.
        let mut pending: Vec<BlockRec> = if meta.tail != 0 {
            self.read_chunk(meta.tail, &dict)?
        } else {
            Vec::new()
        };
        if pending.len() as u64 != meta.count % BLOCK_CHUNK {
            return Err(corrupt("archive v4 last block chunk has another length"));
        }
        pending.extend_from_slice(blocks);
        let mut at = meta.dat_len;
        let mut out = Vec::new();
        let mut offsets = Vec::new();
        let mut tail = 0;
        let threads = threads.clamp(1, 32);
        if threads == 1 || pending.len() < (BLOCK_CHUNK as usize) * 64 {
            let mut comp = compressor(level, &dict)?;
            for chunk in pending.chunks(BLOCK_CHUNK as usize) {
                let frame = comp.compress(&chunk_bytes(chunk))?;
                let packed = pack(at + out.len() as u64, frame.len() as u64)?;
                if chunk.len() as u64 == BLOCK_CHUNK {
                    offsets.push(packed);
                } else {
                    tail = packed;
                }
                out.extend_from_slice(&frame);
                if out.len() >= 8 << 20 {
                    self.dat.write_all_at(&out, at)?;
                    at += out.len() as u64;
                    out.clear();
                }
            }
        } else {
            // Bounded windows keep compressed frame buffers small on large partitions.
            for window in pending.chunks((BLOCK_CHUNK as usize) * 4096) {
                let chunks: Vec<&[BlockRec]> = window.chunks(BLOCK_CHUNK as usize).collect();
                let n_workers = threads.min(chunks.len()).max(1);
                let per = chunks.len().div_ceil(n_workers).max(1);
                let parts: Vec<Result<Vec<Vec<u8>>, Error>> = std::thread::scope(|scope| {
                    let workers: Vec<_> = chunks
                        .chunks(per)
                        .map(|part| {
                            let dict = &dict;
                            scope.spawn(move || -> Result<Vec<Vec<u8>>, Error> {
                                let mut comp = compressor(level, dict)?;
                                part.iter()
                                    .map(|chunk| Ok(comp.compress(&chunk_bytes(chunk))?))
                                    .collect()
                            })
                        })
                        .collect();
                    workers
                        .into_iter()
                        .map(|w| w.join().expect("block chunk compressor panicked"))
                        .collect()
                });
                let mut chunk_iter = chunks.into_iter();
                for part in parts {
                    for frame in part? {
                        let chunk = chunk_iter.next().unwrap();
                        let packed = pack(at + out.len() as u64, frame.len() as u64)?;
                        if chunk.len() as u64 == BLOCK_CHUNK {
                            offsets.push(packed);
                        } else {
                            tail = packed;
                        }
                        out.extend_from_slice(&frame);
                        if out.len() >= 8 << 20 {
                            self.dat.write_all_at(&out, at)?;
                            at += out.len() as u64;
                            out.clear();
                        }
                    }
                }
            }
        }
        self.dat.write_all_at(&out, at)?;
        at += out.len() as u64;
        let off_bytes: Vec<u8> = offsets.iter().flat_map(|o| o.to_le_bytes()).collect();
        self.off.write_all_at(&off_bytes, keep as u64 * 8)?;
        let mut prefixes = Vec::with_capacity(blocks.len() * 8);
        for b in blocks {
            prefixes.extend_from_slice(&b.0[..8]);
        }
        self.pfx.write_all_at(&prefixes, meta.count * 8)?;
        self.dat.sync_data()?;
        self.off.sync_data()?;
        self.pfx.sync_data()?;
        Ok(BlocksAppend {
            meta: BlocksMeta {
                first: if meta.count == 0 { first } else { meta.first },
                count: meta.count + blocks.len() as u64,
                dat_len: at,
                tail,
                dict: meta.dict,
            },
            offsets,
            keep,
            dict: None,
        })
    }

    /// Cut the files back to end at block `last`, which they hold. As
    /// [`Self::append`], in two steps.
    pub(crate) fn cut(&self, last: u64) -> Result<BlocksAppend, Error> {
        let meta = self.meta();
        let count = match last.checked_sub(meta.first) {
            Some(n) if n < meta.count => n + 1,
            _ => {
                return Err(Error::UnSupported(format!(
                    "archive v4 block files do not hold block {last}"
                )))
            }
        };
        let keep = (count / BLOCK_CHUNK) as usize;
        let rest = (count % BLOCK_CHUNK) as usize;
        let mut new = BlocksMeta {
            count,
            tail: 0,
            ..meta
        };
        if rest > 0 {
            // The blocks of the chunk `last` is in, up to it, as a new last
            // chunk after everything else.
            let (packed, dict) = {
                let st = self.state.read().unwrap();
                (st.offset(keep).unwrap_or(st.meta.tail), st.dict.clone())
            };
            let mut blocks = self.read_chunk(packed, &dict)?;
            blocks.truncate(rest);
            let frame = compressor(LEVEL, &dict)?.compress(&chunk_bytes(&blocks))?;
            self.dat.write_all_at(&frame, meta.dat_len)?;
            self.dat.sync_data()?;
            new.tail = pack(meta.dat_len, frame.len() as u64)?;
            new.dat_len += frame.len() as u64;
        }
        Ok(BlocksAppend {
            meta: new,
            offsets: Vec::new(),
            keep,
            dict: None,
        })
    }

    /// Make an append (or a cut) that the manifest now records part of the
    /// files.
    pub(crate) fn publish(&self, append: BlocksAppend) -> Result<(), Error> {
        let mut st = self.state.write().unwrap();
        let cut = append.meta.count < st.meta.count;
        if cut {
            // What the files held after it must not come back with a later
            // append of other blocks. Unmap `blocks.off` BEFORE truncating so
            // no live mapping ever extends past EOF.
            st.mapped = Mmap::empty();
            st.mapped_chunks = 0;
            st.tail_offsets.clear();
            st.tail_offsets.shrink_to_fit();
            self.cache.clear();
            self.off.set_len(append.keep as u64 * 8)?;
            self.pfx.set_len(append.meta.count * 8)?;
            st.mapped = Mmap::open_file(&self.off, append.keep * 8, false)?;
            st.mapped_chunks = append.keep;
        } else {
            let mapped_chunks = st.mapped_chunks;
            debug_assert!(append.keep >= mapped_chunks);
            st.tail_offsets.truncate(append.keep - mapped_chunks);
            st.tail_offsets.extend_from_slice(&append.offsets);
            if st.tail_offsets.len() >= REMAP_CHUNKS {
                let total = mapped_chunks + st.tail_offsets.len();
                if let Ok(mapped) = Mmap::open_file(&self.off, total * 8, false) {
                    st.mapped = mapped;
                    st.mapped_chunks = total;
                    st.tail_offsets.clear();
                    st.tail_offsets.shrink_to_fit();
                }
            }
        }
        st.meta = append.meta;
        if let Some(dict) = append.dict {
            st.dict = dict;
        }
        Ok(())
    }
}

/// The valid part of the code files, as the manifest records it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CodesMeta {
    pub(crate) count: u64,
    /// Bytes of `code.dat`.
    pub(crate) dat_len: u64,
    /// Whether codes are written with the dictionary in `code.dict`.
    pub(crate) dict: bool,
}

const _: () = assert!(CODE_ENTRY as usize == codemap::RECORD);

/// The variable that sets the `save_from` of [`Codes::open`].
pub(crate) const SAVE_FROM_VAR: &str = "ARCHIVE_V4_CODE_MAP_MIN_CODES";

/// Where the codes are, by the first 8 bytes of their hash: what a lookup
/// reads. It is never changed, but replaced as a whole, so that a lookup
/// takes it under the lock and reads it without: the mapped file may have
/// to be read from the device. The first `map.count()` records of
/// `code.idx` are in `map`, the `merging.len()` after them in `merging`,
/// the rest in `recent`.
struct CodeTables {
    /// The table saved in `code.map`.
    map: Arc<Map>,
    /// What a merge in the background is adding to it: still looked up
    /// here until the table that has it takes the place of `map`.
    merging: Arc<Runs>,
    /// Those added since.
    recent: Runs,
}

impl CodeTables {
    /// Where the codes whose hash begins with `p` are, oldest first.
    #[inline]
    fn candidates(&self, p: u64) -> Option<CodeCandidates> {
        let mut found = None;
        let mut add = |place: u64| {
            found = Some(match found.take() {
                None => CodeCandidates::One(place),
                Some(CodeCandidates::One(first)) => CodeCandidates::Many(vec![first, place]),
                Some(CodeCandidates::Many(mut many)) => {
                    many.push(place);
                    CodeCandidates::Many(many)
                }
            });
        };
        self.map.find(p, &mut add);
        self.merging.find(p, &mut add);
        self.recent.find(p, &mut add);
        found
    }

    /// These with the codes of `batch`, which is sorted, after them.
    fn with(&self, batch: Arc<Vec<Entry>>) -> Self {
        let mut recent = self.recent.clone();
        recent.push(batch);
        Self {
            map: self.map.clone(),
            merging: self.merging.clone(),
            recent,
        }
    }
}

struct CodesState {
    meta: CodesMeta,
    /// See [`Codes::open`].
    save_from: u64,
    tables: Arc<CodeTables>,
    /// After a merge failed: the codes `recent` must have before the next.
    retry_at: usize,
    /// A merge found the saved table damaged, and it is not built again yet.
    damaged: bool,
    dict: Arc<Dict>,
}

impl CodesState {
    /// Codes after the saved table that start a merge: as many as are to be
    /// saved first, or added to it at once.
    fn merge_at(&self) -> usize {
        match self.tables.map.count() {
            0 => self.save_from as usize,
            saved => merge_step(saved),
        }
    }

    fn merge_due(&self) -> bool {
        self.save_from > 0
            && self.tables.merging.is_empty()
            && self.tables.recent.len() >= self.merge_at().max(self.retry_at)
    }
}

/// Codes added to a saved table of `count` at once.
fn merge_step(count: u64) -> usize {
    codemap::MERGE_MIN.max((count / codemap::MERGE_SHARE) as usize)
}

/// An append to the code files, as [`BlocksAppend`].
pub(crate) struct CodesAppend {
    pub(crate) meta: CodesMeta,
    entries: Vec<(u64, u64)>,
    dict: Option<Arc<Dict>>,
}

/// Give `each` the records `from..to` of `code.idx` as entries of the
/// table, in the order written.
fn idx_entries(
    idx: &File,
    from: u64,
    to: u64,
    pace: Pace,
    mut each: impl FnMut(Entry) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut at = from * CODE_ENTRY;
    let end = to * CODE_ENTRY;
    let mut buf = vec![0u8; (end.saturating_sub(at)).min(CODE_ENTRY << 14) as usize];
    while at < end {
        let n = (end - at).min(buf.len() as u64) as usize;
        idx.read_exact_at(&mut buf[..n], at)?;
        for e in buf[..n].chunks_exact(CODE_ENTRY as usize) {
            each((prefix(e[..32].try_into().unwrap()), packed_of(e)?))?;
        }
        at += n as u64;
        pace(n as u64)?;
    }
    Ok(())
}

/// Where the code of a record of `code.idx` is in `code.dat`.
fn packed_of(record: &[u8]) -> Result<u64, Error> {
    let offset = u64::from_le_bytes(record[32..40].try_into().unwrap());
    let len = u32::from_le_bytes(record[40..44].try_into().unwrap());
    pack(offset, len as u64)
}

/// The table saved in `dir`, when it is of the first records of `idx` and
/// of no more than the `count` the manifest has. One that is not is
/// removed, and the table is empty.
fn saved_map(dir: &Path, idx: &File, count: u64) -> Map {
    let path = dir.join(codemap::FILE);
    let why = match Map::open(&path) {
        Ok(None) => return Map::empty(),
        Ok(Some(map)) if map.count() == 0 => return map,
        Ok(Some(map)) if map.count() > count => {
            format!("it has {} codes, the manifest {count}", map.count())
        }
        Ok(Some(map)) => {
            let mut last = [0u8; codemap::RECORD];
            match idx.read_exact_at(&mut last, (map.count() - 1) * CODE_ENTRY) {
                Ok(()) if last == *map.last() => return map,
                Ok(()) => "it ends at another code than code.idx has there".to_string(),
                Err(e) => e.to_string(),
            }
        }
        Err(e) => e.to_string(),
    };
    warn!(target: "archive_v4", "code table {path:?} is not used: {why}");
    let _ = std::fs::remove_file(&path);
    Map::empty()
}

/// The table of the first `count` records of `idx`, built and saved.
fn build_map(dir: &Path, idx: &File, count: u64, pace: Pace) -> Result<Map, Error> {
    let mut last = [0u8; codemap::RECORD];
    idx.read_exact_at(&mut last, (count - 1) * CODE_ENTRY)?;
    let mut builder = codemap::Builder::new(dir, count, last, pace)?;
    idx_entries(idx, 0, count, pace, |e| builder.add(e))?;
    let map = builder.finish()?;
    // All of it was read, once: the lookups read none of it.
    fadvise_dontneed(idx);
    Ok(map)
}

/// Contract code by hash.
pub(crate) struct Codes {
    dir: PathBuf,
    dat: Arc<File>,
    idx: File,
    state: RwLock<CodesState>,
}

/// Maximum byte gap between adjacent sorted records in `code.dat` that will be
/// coalesced into a single `pread` syscall.
const CODE_SPAN_MAX_GAP: u64 = 16 << 10;
/// Maximum size of a single coalesced `pread` span in `code.dat`.
const CODE_SPAN_MAX_BYTES: u64 = 256 << 10;
/// Stack capacity for zero-heap-allocation batch metadata in [`Codes::get_many`].
const STACK_CODE_BATCH: usize = 64;

#[inline]
fn advise_willneed_range(file: &File, offset: u64, len: usize) {
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::io::AsRawFd;
        libc::posix_fadvise(
            file.as_raw_fd(),
            offset as libc::off_t,
            len as libc::off_t,
            libc::POSIX_FADV_WILLNEED,
        );
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, offset, len);
}

enum CodeCandidates {
    One(u64),
    Many(Vec<u64>),
}

impl CodeCandidates {
    #[inline]
    fn as_slice(&self) -> &[u64] {
        match self {
            Self::One(p) => std::slice::from_ref(p),
            Self::Many(v) => v.as_slice(),
        }
    }
}

#[derive(Clone, Copy)]
struct CodeTask {
    /// First candidate `offset << 24 | len`. Sorting by this `u64` orders tasks
    /// monotonically by `(offset, len)` without unpacking.
    packed_first: u64,
    order_start: u32,
    order_end: u32,
    /// `u32::MAX` when there is a single candidate; otherwise index into
    /// `collision_lists` holding all candidates for a colliding 64-bit prefix.
    extra_idx: u32,
}

impl CodeTask {
    const EMPTY: Self = Self {
        packed_first: 0,
        order_start: 0,
        order_end: 0,
        extra_idx: u32::MAX,
    };
}

#[derive(Clone, Copy)]
struct CodeSpan {
    offset: u64,
    len: usize,
    task_start: u32,
    task_end: u32,
}

impl CodeSpan {
    const EMPTY: Self = Self {
        offset: 0,
        len: 0,
        task_start: 0,
        task_end: 0,
    };
}

fn decode_code_record(
    rec: &[u8],
    hash: &[u8; 32],
    dict: &Dict,
    dctx: &mut zstd_safe::DCtx<'static>,
) -> Result<Option<Vec<u8>>, Error> {
    if rec.len() < 32 {
        return Err(corrupt("short archive v4 code record"));
    }
    if rec[..32] == *hash {
        return decompress_frame_dctx(dctx, &rec[32..], dict, MAX_RAW, "archive v4 code").map(Some);
    }
    if rec[..8] != hash[..8] {
        return Err(corrupt("archive v4 code index points at another code"));
    }
    Ok(None)
}

fn read_code_candidates_with_ctx(
    dat: &File,
    buf: &mut Vec<u8>,
    dctx: &mut zstd_safe::DCtx<'static>,
    dict: &Dict,
    hash: &[u8; 32],
    candidates: &[u64],
) -> Result<Option<Vec<u8>>, Error> {
    for &packed in candidates {
        let (offset, len) = unpack(packed);
        if len < 32 {
            return Err(corrupt("short archive v4 code record"));
        }
        if buf.len() < len {
            buf.resize(len, 0);
        }
        dat.read_exact_at(&mut buf[..len], offset)?;
        if let Some(code) = decode_code_record(&buf[..len], hash, dict, dctx)? {
            return Ok(Some(code));
        }
    }
    Ok(None)
}

/// A record of `code.dat`: the hash, then the code.
fn read_code_record(dat: &File, packed: u64, dict: &Dict) -> Result<Code, Error> {
    let (offset, len) = unpack(packed);
    if len < 32 {
        return Err(corrupt("short archive v4 code record"));
    }
    let mut record = vec![0u8; len];
    dat.read_exact_at(&mut record, offset)?;
    let code = decompress_frame(&record[32..], dict, MAX_RAW, "archive v4 code")?;
    Ok((record[..32].try_into().unwrap(), code))
}

/// A code and its hash.
pub(crate) type Code = ([u8; 32], Vec<u8>);

/// Every code of the files once, in hash order, from the table on disk
/// (`code.idx`), which has the whole hash of each. A code written twice is
/// given once.
pub(crate) struct CodeScan {
    dat: Arc<File>,
    dict: Arc<Dict>,
    /// The hash and where the code is, sorted by hash.
    entries: std::vec::IntoIter<([u8; 32], u64)>,
    /// The hash given last.
    last: Option<[u8; 32]>,
}

impl CodeScan {
    pub(crate) fn next(&mut self) -> Result<Option<Code>, Error> {
        for (hash, packed) in self.entries.by_ref() {
            // Every entry is read, a repeat too: one that points at another
            // code is found, not dropped as a repeat.
            let code = read_code_record(&self.dat, packed, &self.dict)?;
            // The hash in `code.dat` is outside the checksummed frame: it
            // must be the one of the table.
            if code.0 != hash {
                return Err(corrupt("archive v4 code index points at another code"));
            }
            if self.last != Some(hash) {
                self.last = Some(hash);
                return Ok(Some(code));
            }
        }
        Ok(None)
    }
}

fn read_code_candidates(
    dat: &File,
    dict: &Dict,
    hash: &[u8; 32],
    candidates: &[u64],
) -> Result<Option<Vec<u8>>, Error> {
    super::file::with_read_scratch_and_dctx(|buf, dctx| {
        read_code_candidates_with_ctx(dat, buf, dctx, dict, hash, candidates)
    })
}

fn prefix(hash: &[u8; 32]) -> u64 {
    u64::from_be_bytes(hash[..8].try_into().unwrap())
}

#[inline]
fn scatter_code(
    out: &mut [Option<Vec<u8>>],
    order: &[u32],
    order_start: u32,
    order_end: u32,
    code: Vec<u8>,
) {
    let s = order_start as usize;
    let e = order_end as usize;
    for &orig_idx in &order[s..e - 1] {
        out[orig_idx as usize] = Some(code.clone());
    }
    out[order[e - 1] as usize] = Some(code);
}

/// Compress each of `codes` with `dict` at `level`, on several threads when
/// that pays.
fn compress_codes(codes: &[&[u8]], dict: &Dict, level: i32) -> Result<Vec<Vec<u8>>, Error> {
    if codes.is_empty() {
        return Ok(Vec::new());
    }
    let threads = if level > 9 && codes.len() >= 64 {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
    } else {
        1
    };
    let enc_dict = (!dict.raw.is_empty())
        .then(|| zstd::dict::EncoderDictionary::copy(&dict.raw, level));
    let enc_dict_ref = enc_dict.as_ref();
    let per = codes.len().div_ceil(threads).max(1);
    let parts: Vec<Result<Vec<Vec<u8>>, Error>> = std::thread::scope(|scope| {
        let workers: Vec<_> = codes
            .chunks(per)
            .map(|part| {
                scope.spawn(move || -> Result<Vec<Vec<u8>>, Error> {
                    if let Some(prepared) = enc_dict_ref {
                        let mut comp =
                            zstd::bulk::Compressor::with_prepared_dictionary(prepared)?;
                        comp.set_parameter(zstd_safe::CParameter::ChecksumFlag(true))?;
                        part.iter().map(|code| Ok(comp.compress(code)?)).collect()
                    } else {
                        let mut comp = compressor(level, dict)?;
                        part.iter().map(|code| Ok(comp.compress(code)?)).collect()
                    }
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("code compressor panicked"))
            .collect()
    });
    let mut out = Vec::with_capacity(codes.len());
    for part in parts {
        out.extend(part?);
    }
    Ok(out)
}

impl Codes {
    /// The code files of `dir`. The table lookups go by is saved in
    /// `code.map` from `save_from` codes on (0: never), and held in memory
    /// until then. A table that was saved is used whatever their number,
    /// unless `save_from` is 0: it is left as it is then, and is what an
    /// open that saves again starts from.
    pub(crate) fn open(dir: &Path, meta: CodesMeta, save_from: u64) -> Result<Self, Error> {
        let dat = open_rw(&dir.join(CODE_DAT), meta.dat_len)?;
        // Kernel readahead stays on, as for `blocks.dat`.
        let idx = open_rw(&dir.join(CODE_IDX), meta.count * CODE_ENTRY)?;
        let started = Instant::now();
        let mut map = if save_from > 0 {
            saved_map(dir, &idx, meta.count)
        } else {
            Map::empty()
        };
        if save_from == 0 && dir.join(codemap::FILE).exists() {
            info!(
                target: "archive_v4",
                "{} is not used, and may be removed: {SAVE_FROM_VAR} is 0",
                codemap::FILE,
            );
        }
        // Enough codes to save and no table, or more after the saved one
        // than a few merges add: it is missing, of an archive written
        // before there was one, or was long not saved. They are not all
        // read into memory.
        let after = meta.count - map.count();
        let build = save_from > 0
            && match map.count() {
                0 => after >= save_from,
                saved => after > 4 * merge_step(saved) as u64,
            };
        let mut built = false;
        if build {
            match build_map(dir, &idx, meta.count, UNPACED) {
                Ok(new) => {
                    map = new;
                    built = true;
                }
                // The table is as it was, and the codes after it are few
                // enough to hold or not: they are held.
                Err(e) => warn!(
                    target: "archive_v4",
                    "building the code table failed, {after} codes are held in memory: {e}",
                ),
            }
        }
        let mut tail = Vec::with_capacity((meta.count - map.count()) as usize);
        idx_entries(&idx, map.count(), meta.count, UNPACED, |e| {
            tail.push(e);
            Ok(())
        })?;
        tail.sort_unstable();
        if meta.count > 0 {
            info!(
                target: "archive_v4",
                "code table of {} codes in {:.1}s: {} in {} ({:.1} MiB{}), {} read from {CODE_IDX}",
                meta.count,
                started.elapsed().as_secs_f64(),
                map.count(),
                codemap::FILE,
                map.file_bytes() as f64 / (1u64 << 20) as f64,
                if built { ", built now" } else { "" },
                tail.len(),
            );
        }
        let mut recent = Runs::default();
        recent.push(Arc::new(tail));
        let dict = if meta.dict {
            std::fs::read(dir.join(CODE_DICT))?
        } else {
            Vec::new()
        };
        Ok(Self {
            dir: dir.to_path_buf(),
            dat: Arc::new(dat),
            idx,
            state: RwLock::new(CodesState {
                meta,
                save_from,
                tables: Arc::new(CodeTables {
                    map: Arc::new(map),
                    merging: Arc::default(),
                    recent,
                }),
                retry_at: 0,
                damaged: false,
                dict: Arc::new(Dict::new(0, dict)),
            }),
        })
    }

    pub(crate) fn meta(&self) -> CodesMeta {
        self.state.read().unwrap().meta
    }

    /// Bytes of memory the table takes: the codes that are not in the
    /// saved table, and of that the part every lookup reads. Its entries
    /// are the kernel's to keep or drop.
    pub(crate) fn mem_bytes(&self) -> u64 {
        let st = self.state.read().unwrap();
        let tables = &st.tables;
        (tables.recent.len() + tables.merging.len()) as u64 * 16
            + tables.map.hot_bytes()
            + st.dict.raw.len() as u64
    }

    /// What a lookup reads, and decompresses with: taken under the lock,
    /// read without it.
    fn tables(&self) -> (Arc<CodeTables>, Arc<Dict>) {
        let st = self.state.read().unwrap();
        (st.tables.clone(), st.dict.clone())
    }

    fn read_record(&self, packed: u64, dict: &Dict) -> Result<Code, Error> {
        read_code_record(&self.dat, packed, dict)
    }

    /// Every code of the files, in hash order: see [`CodeScan`].
    pub(crate) fn scan(&self) -> Result<CodeScan, Error> {
        let st = self.state.read().unwrap();
        // The table on disk has the whole hash of every code; the one in
        // memory only the first 8 bytes.
        let len = st.meta.count * CODE_ENTRY;
        let mut entries = Vec::with_capacity(st.meta.count as usize);
        let mut buf = vec![0u8; (CODE_ENTRY as usize) << 14];
        let mut at = 0u64;
        while at < len {
            let n = (len - at).min(buf.len() as u64) as usize;
            self.idx.read_exact_at(&mut buf[..n], at)?;
            for e in buf[..n].as_chunks::<{ CODE_ENTRY as usize }>().0 {
                let offset = u64::from_le_bytes(e[32..40].try_into().unwrap());
                let len = u32::from_le_bytes(e[40..44].try_into().unwrap());
                entries.push((
                    <[u8; 32]>::try_from(&e[..32]).unwrap(),
                    pack(offset, len as u64)?,
                ));
            }
            at += n as u64;
        }
        entries.sort_unstable();
        Ok(CodeScan {
            dat: self.dat.clone(),
            dict: st.dict.clone(),
            entries: entries.into_iter(),
            last: None,
        })
    }

    /// The code with hash `hash`.
    pub(crate) fn get(&self, hash: &[u8; 32]) -> Result<Option<Vec<u8>>, Error> {
        let (tables, dict) = self.tables();
        let Some(candidates) = tables.candidates(prefix(hash)) else {
            return Ok(None);
        };
        read_code_candidates(&self.dat, &dict, hash, candidates.as_slice())
    }

    /// Batched [`Self::get`]: deduplicates input hashes on stack buffers (for
    /// `N <= 64`), resolves all 64-bit prefixes in the tables as they are
    /// when it begins, sorts and coalesces nearby `code.dat` records into
    /// shared `pread` spans, issues Linux `POSIX_FADV_WILLNEED` readahead
    /// across spans, and decompresses under a single thread-local Zstd `DCtx`
    /// borrow.
    pub(crate) fn get_many(&self, hashes: &[&[u8; 32]]) -> Result<Vec<Option<Vec<u8>>>, Error> {
        let n = hashes.len();
        match n {
            0 => return Ok(Vec::new()),
            1 => return Ok(vec![self.get(hashes[0])?]),
            _ => {}
        }

        let mut order_stack = [0u32; STACK_CODE_BATCH];
        let mut order_heap = Vec::new();
        let order: &mut [u32] = if n <= STACK_CODE_BATCH {
            for (i, slot) in order_stack[..n].iter_mut().enumerate() {
                *slot = i as u32;
            }
            &mut order_stack[..n]
        } else {
            order_heap.extend(0..n as u32);
            order_heap.as_mut_slice()
        };
        // Equal hashes are next to each other, and are looked up once.
        order.sort_unstable_by(|&a, &b| hashes[a as usize].cmp(hashes[b as usize]));

        let mut tasks_stack = [CodeTask::EMPTY; STACK_CODE_BATCH];
        let mut tasks_heap = Vec::new();
        let mut task_len = 0usize;
        let mut collision_lists: Vec<Vec<u64>> = Vec::new();

        let (tables, dict) = self.tables();
        {
            let mut s = 0usize;
            while s < n {
                let h = hashes[order[s] as usize];
                let mut e = s + 1;
                while e < n && hashes[order[e] as usize] == h {
                    e += 1;
                }
                if let Some(cands) = tables.candidates(prefix(h)) {
                    let (packed_first, extra_idx) = match cands {
                        CodeCandidates::One(p) => (p, u32::MAX),
                        CodeCandidates::Many(v) => {
                            let first = v[0];
                            let idx = collision_lists.len() as u32;
                            collision_lists.push(v);
                            (first, idx)
                        }
                    };
                    let task = CodeTask {
                        packed_first,
                        order_start: s as u32,
                        order_end: e as u32,
                        extra_idx,
                    };
                    if n <= STACK_CODE_BATCH {
                        tasks_stack[task_len] = task;
                    } else {
                        tasks_heap.push(task);
                    }
                    task_len += 1;
                }
                s = e;
            }
        }

        let mut out: Vec<Option<Vec<u8>>> = vec![None; n];
        if task_len == 0 {
            return Ok(out);
        }

        let tasks: &mut [CodeTask] = if n <= STACK_CODE_BATCH {
            &mut tasks_stack[..task_len]
        } else {
            tasks_heap.as_mut_slice()
        };
        tasks.sort_unstable_by_key(|t| t.packed_first);

        let mut spans_stack = [CodeSpan::EMPTY; STACK_CODE_BATCH];
        let mut spans_heap = Vec::new();
        let mut span_len = 0usize;
        {
            let mut push_span = |span: CodeSpan| {
                if task_len <= STACK_CODE_BATCH {
                    spans_stack[span_len] = span;
                } else {
                    spans_heap.push(span);
                }
                span_len += 1;
            };
            let mut i = 0usize;
            while i < task_len {
                let first = tasks[i];
                let (start_off, first_len) = unpack(first.packed_first);
                if first.extra_idx != u32::MAX || first_len < 32 {
                    push_span(CodeSpan {
                        offset: start_off,
                        len: first_len,
                        task_start: i as u32,
                        task_end: (i + 1) as u32,
                    });
                    i += 1;
                    continue;
                }
                let mut end_off = start_off + first_len as u64;
                let mut j = i + 1;
                while j < task_len {
                    let next = tasks[j];
                    if next.extra_idx != u32::MAX {
                        break;
                    }
                    let (next_off, next_len) = unpack(next.packed_first);
                    if next_len < 32 {
                        break;
                    }
                    let next_end = next_off + next_len as u64;
                    let merged_end = end_off.max(next_end);
                    if next_off > end_off + CODE_SPAN_MAX_GAP
                        || merged_end - start_off > CODE_SPAN_MAX_BYTES
                    {
                        break;
                    }
                    end_off = merged_end;
                    j += 1;
                }
                push_span(CodeSpan {
                    offset: start_off,
                    len: (end_off - start_off) as usize,
                    task_start: i as u32,
                    task_end: j as u32,
                });
                i = j;
            }
        }

        let spans: &[CodeSpan] = if task_len <= STACK_CODE_BATCH {
            &spans_stack[..span_len]
        } else {
            spans_heap.as_slice()
        };
        if spans.len() >= 2 {
            for span in spans {
                advise_willneed_range(&self.dat, span.offset, span.len);
            }
        }

        super::file::with_read_scratch_and_dctx(|buf, dctx| -> Result<(), Error> {
            for span in spans {
                let t_start = span.task_start as usize;
                let t_end = span.task_end as usize;
                if t_end == t_start + 1 && tasks[t_start].extra_idx != u32::MAX {
                    let task = tasks[t_start];
                    let h = hashes[order[task.order_start as usize] as usize];
                    let cands = &collision_lists[task.extra_idx as usize];
                    if let Some(code) =
                        read_code_candidates_with_ctx(&self.dat, buf, dctx, &dict, h, cands)?
                    {
                        scatter_code(&mut out, order, task.order_start, task.order_end, code);
                    }
                    continue;
                }
                for task in &tasks[t_start..t_end] {
                    if unpack(task.packed_first).1 < 32 {
                        return Err(corrupt("short archive v4 code record"));
                    }
                }
                if buf.len() < span.len {
                    buf.resize(span.len, 0);
                }
                self.dat.read_exact_at(&mut buf[..span.len], span.offset)?;
                for task in &tasks[t_start..t_end] {
                    let (rec_off, rec_len) = unpack(task.packed_first);
                    let rel = (rec_off - span.offset) as usize;
                    let h = hashes[order[task.order_start as usize] as usize];
                    if let Some(code) =
                        decode_code_record(&buf[rel..rel + rec_len], h, &dict, dctx)?
                    {
                        scatter_code(&mut out, order, task.order_start, task.order_end, code);
                    }
                }
            }
            Ok(())
        })?;

        Ok(out)
    }

    /// Whether the files hold the code with hash `hash`.
    pub(crate) fn contains(&self, hash: &[u8; 32]) -> Result<bool, Error> {
        let Some(candidates) = self.tables().0.candidates(prefix(hash)) else {
            return Ok(false);
        };
        for &packed in candidates.as_slice() {
            let (offset, _) = unpack(packed);
            let mut stored = [0u8; 32];
            self.dat.read_exact_at(&mut stored, offset)?;
            if stored == *hash {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A dictionary for files that have none, from `codes`: the codes
    /// written from now on use it. As [`Self::append`], in two steps;
    /// `None` when there is too little to learn from, or the files have
    /// one.
    pub(crate) fn train(&self, codes: &[&[u8]]) -> Result<Option<CodesAppend>, Error> {
        let meta = self.meta();
        if meta.dict {
            return Ok(None);
        }
        let raw = train_dict(codes, CODE_DICT_BYTES);
        if raw.is_empty() {
            return Ok(None);
        }
        write_dict(&self.dir, CODE_DICT, &raw)?;
        Ok(Some(CodesAppend {
            meta: CodesMeta { dict: true, ..meta },
            entries: Vec::new(),
            dict: Some(Arc::new(Dict::new(0, raw))),
        }))
    }

    /// [`Self::train`] on codes the files hold, once they hold enough: for
    /// an archive that began without code to learn from.
    pub(crate) fn train_from_stored(&self) -> Result<Option<CodesAppend>, Error> {
        let (count, dict) = {
            let st = self.state.read().unwrap();
            if st.meta.dict || st.meta.count < CODE_DICT_AFTER {
                return Ok(None);
            }
            (st.meta.count, st.dict.clone())
        };
        // Of every code held, in the order written, which is the order of
        // `code.idx`.
        let stride = (count as usize / CODE_DICT_SAMPLES).max(1);
        let mut codes = Vec::with_capacity(count as usize / stride + 1);
        let mut record = [0u8; CODE_ENTRY as usize];
        for i in (0..count).step_by(stride) {
            self.idx.read_exact_at(&mut record, i * CODE_ENTRY)?;
            codes.push(self.read_record(packed_of(&record)?, &dict)?.1);
        }
        let codes: Vec<&[u8]> = codes.iter().map(Vec::as_slice).collect();
        self.train(&codes)
    }

    /// Write the codes the files do not hold yet, compressed at `level`,
    /// and sync them; see [`Blocks::append`].
    pub(crate) fn append<'a>(
        &self,
        codes: impl IntoIterator<Item = (&'a [u8; 32], &'a [u8])>,
        level: i32,
    ) -> Result<CodesAppend, Error> {
        let (meta, dict) = {
            let st = self.state.read().unwrap();
            (st.meta, st.dict.clone())
        };
        let mut seen: HashMap<[u8; 32], ()> = HashMap::new();
        let mut new: Vec<(&[u8; 32], &[u8])> = Vec::new();
        for (hash, code) in codes {
            if seen.insert(*hash, ()).is_none() && !self.contains(hash)? {
                new.push((hash, code));
            }
        }
        if new.is_empty() {
            return Ok(CodesAppend {
                meta,
                entries: Vec::new(),
                dict: None,
            });
        }
        let raw: Vec<&[u8]> = new.iter().map(|(_, code)| *code).collect();
        let frames = compress_codes(&raw, &dict, level)?;
        let mut at = meta.dat_len;
        let (mut out, mut idx) = (Vec::new(), Vec::new());
        let mut entries: Vec<(u64, u64)> = Vec::with_capacity(new.len());
        for ((hash, _), frame) in new.iter().zip(&frames) {
            let offset = at + out.len() as u64;
            let len = 32 + frame.len() as u64;
            entries.push((prefix(hash), pack(offset, len)?));
            out.extend_from_slice(*hash);
            out.extend_from_slice(frame);
            idx.extend_from_slice(*hash);
            idx.extend_from_slice(&offset.to_le_bytes());
            idx.extend_from_slice(&(len as u32).to_le_bytes());
            if out.len() >= 8 << 20 {
                self.dat.write_all_at(&out, at)?;
                at += out.len() as u64;
                out.clear();
            }
        }
        self.dat.write_all_at(&out, at)?;
        at += out.len() as u64;
        self.idx.write_all_at(&idx, meta.count * CODE_ENTRY)?;
        self.dat.sync_data()?;
        self.idx.sync_data()?;
        Ok(CodesAppend {
            meta: CodesMeta {
                count: meta.count + entries.len() as u64,
                dat_len: at,
                dict: meta.dict,
            },
            entries,
            dict: None,
        })
    }

    /// Make an append that the manifest now records part of the files.
    pub(crate) fn publish(&self, append: CodesAppend) {
        let mut entries = append.entries;
        entries.sort_unstable();
        let batch = Arc::new(entries);
        // The runs may be long, so they are merged without the lock: no
        // lookup waits for that. Only a merge into the saved table that
        // ends meanwhile makes it start over.
        let (mut before, _) = self.tables();
        let mut after = Arc::new(before.with(batch.clone()));
        let mut st = self.state.write().unwrap();
        while !Arc::ptr_eq(&st.tables, &before) {
            before = st.tables.clone();
            drop(st);
            after = Arc::new(before.with(batch.clone()));
            st = self.state.write().unwrap();
        }
        st.meta = append.meta;
        if let Some(dict) = append.dict {
            st.dict = dict;
        }
        st.tables = after;
    }

    /// Whether the codes after the saved table are enough for [`Self::save`].
    #[cfg(test)]
    pub(crate) fn save_due(&self) -> bool {
        self.state.read().unwrap().merge_due()
    }

    /// Whether a [`Self::save`] must not wait any longer for the lookups to
    /// calm down: the codes in memory are twice as many as start one, or
    /// the saved table was found damaged.
    pub(crate) fn save_overdue(&self) -> bool {
        let st = self.state.read().unwrap();
        st.damaged || st.tables.merging.len() + st.tables.recent.len() >= 2 * st.merge_at()
    }

    /// Merge the codes after the saved table into it when they are enough;
    /// whether it was done. `pace` is told of every read and write. When it
    /// fails the codes stay in memory and are looked up there, and the next
    /// one waits for more of them.
    pub(crate) fn save(&self, pace: Pace) -> Result<bool, Error> {
        let started = Instant::now();
        let (old, batch, damaged) = {
            let mut st = self.state.write().unwrap();
            // Also while another is merging.
            if !st.merge_due() {
                return Ok(false);
            }
            let old = st.tables.map.clone();
            let batch = Arc::new(st.tables.recent.clone());
            st.tables = Arc::new(CodeTables {
                map: old.clone(),
                merging: batch.clone(),
                recent: Runs::default(),
            });
            (old, batch, st.damaged)
        };
        // One that panics must not leave its codes in `merging` for good:
        // no other merge would start.
        let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.save_with(&old, &batch, damaged, pace)
        }))
        .unwrap_or_else(|_| Err(corrupt("the merge of the archive v4 code table panicked")));
        let mut st = self.state.write().unwrap();
        match saved {
            Ok(map) => {
                info!(
                    target: "archive_v4",
                    "code table saved in {:.1}s: {} codes, {} of them new, {:.1} MiB",
                    started.elapsed().as_secs_f64(),
                    map.count(),
                    batch.len(),
                    map.file_bytes() as f64 / (1u64 << 20) as f64,
                );
                st.tables = Arc::new(CodeTables {
                    map: Arc::new(map),
                    merging: Arc::default(),
                    recent: st.tables.recent.clone(),
                });
                st.retry_at = 0;
                st.damaged = false;
                Ok(true)
            }
            Err(e) => {
                // In `recent` again, before those added since.
                let mut recent = Runs::clone(&batch);
                for run in st.tables.recent.clone().into_runs() {
                    recent.push(run);
                }
                st.retry_at = recent.len() + merge_step(old.count());
                st.tables = Arc::new(CodeTables {
                    map: old,
                    merging: Arc::default(),
                    recent,
                });
                Err(e)
            }
        }
    }

    /// Write the table of `old` and `batch`, the next `batch.len()` records
    /// of `code.idx`, in the place of `old`: from those two, or from
    /// `code.idx` when `old` is `damaged`.
    fn save_with(&self, old: &Map, batch: &Runs, damaged: bool, pace: Pace) -> Result<Map, Error> {
        let count = old.count() + batch.len() as u64;
        if !damaged {
            let mut last = [0u8; codemap::RECORD];
            self.idx
                .read_exact_at(&mut last, (count - 1) * CODE_ENTRY)?;
            let added = batch.len() as u64;
            match codemap::merge(&self.dir, old, batch.sorted(), added, last, pace)? {
                Merged::Saved(map) => return Ok(map),
                // Lookups may miss codes of it, and every merge would find
                // the same.
                Merged::Damaged(e) => {
                    error!(
                        target: "archive_v4",
                        "{} is damaged and is built again from {CODE_IDX}, codes may be missed until then: {e}",
                        codemap::FILE,
                    );
                    self.state.write().unwrap().damaged = true;
                }
            }
        }
        build_map(&self.dir, &self.idx, count, pace)
    }
}

/// Create the (empty) files in a new store directory.
pub(crate) fn create(dir: &Path) -> Result<(), Error> {
    for name in [BLOCKS_DAT, BLOCKS_OFF, BLOCKS_PFX, CODE_DAT, CODE_IDX] {
        File::create(dir.join(name))?.sync_all()?;
    }
    // Of the files that were here before, if any.
    match std::fs::remove_file(dir.join(codemap::FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    sync_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("leafage-v4-side-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        create(&dir).unwrap();
        dir
    }

    fn block(n: u64) -> BlockRec {
        if n % 11 == 5 {
            // Never written.
            return ([0u8; 32], Arc::from(&[][..]));
        }
        let mut hash = [0x5au8; 32];
        hash[..8].copy_from_slice(&n.to_be_bytes());
        let info: Vec<u8> = (0..(n % 300) as usize + 1)
            .map(|i| (i as u64 * n) as u8)
            .collect();
        (hash, Arc::from(info))
    }

    fn check(blocks: &Blocks, first: u64, last: u64) {
        assert_eq!(blocks.meta().last(), Some(last));
        assert_eq!(blocks.get(first - 1).unwrap(), None);
        assert_eq!(blocks.get(last + 1).unwrap(), None);
        for n in first..=last {
            let want = block(n);
            let got = blocks.get(n).unwrap();
            assert_eq!(
                got,
                (want.0 != [0u8; 32]).then_some(want.clone()),
                "block {n}"
            );
        }
        let mut seen = Vec::new();
        blocks
            .scan_prefixes(0, u64::MAX, &mut |n, prefix| {
                seen.push((n, prefix));
                Ok(())
            })
            .unwrap();
        let want: Vec<_> = (first..=last)
            .map(|n| (n, u64::from_be_bytes(block(n).0[..8].try_into().unwrap())))
            .collect();
        assert_eq!(seen, want);
    }

    #[test]
    fn blocks_append_reopen_and_cut() {
        let dir = dir("blocks");
        let mut meta = BlocksMeta::default();
        let first = 1000u64;
        let mut next = first;
        // Appends of many sizes: chunks filled, left open, extended.
        for (round, n) in [1u64, 3, 12, 1, 16, 40, 7, 0, 25].into_iter().enumerate() {
            let blocks = Blocks::open(&dir, meta, 1 << 20).unwrap();
            let recs: Vec<BlockRec> = (next..next + n).map(block).collect();
            let append = blocks.append(next, &recs, LEVEL).unwrap();
            // Not there before it is published.
            if n > 0 {
                assert_eq!(blocks.get(next).unwrap(), None);
            }
            meta = append.meta;
            blocks.publish(append).unwrap();
            next += n;
            check(&blocks, first, next - 1);
            if round % 2 == 0 {
                // An append the manifest never recorded is cut off.
                let lost = blocks
                    .append(next, &[block(next), block(next + 1)], LEVEL)
                    .unwrap();
                assert_eq!(lost.meta.count, meta.count + 2);
            }
        }
        // A block that does not follow is refused.
        let blocks = Blocks::open(&dir, meta, 1 << 20).unwrap();
        assert!(blocks.append(next + 1, &[block(next + 1)], LEVEL).is_err());
        check(&blocks, first, next - 1);
        // A cut to a block the files do not hold is refused.
        for last in [first - 1, 0, next, u64::MAX] {
            assert!(blocks.cut(last).is_err(), "cut to {last}");
        }
        // Cuts: into a chunk, onto a chunk's end, then appends go on.
        for last in [first + 70, first + 63, first + 2] {
            let cut = blocks.cut(last).unwrap();
            meta = cut.meta;
            blocks.publish(cut).unwrap();
            check(&blocks, first, last);
            let blocks = Blocks::open(&dir, meta, 1 << 20).unwrap();
            check(&blocks, first, last);
        }
        let recs: Vec<BlockRec> = (first + 3..first + 50).map(block).collect();
        let append = blocks.append(first + 3, &recs, LEVEL).unwrap();
        meta = append.meta;
        blocks.publish(append).unwrap();
        check(&blocks, first, first + 49);
        check(
            &Blocks::open(&dir, meta, 1 << 20).unwrap(),
            first,
            first + 49,
        );
        // A dictionary comes once there are blocks to learn from; chunks
        // written before and after it are read alike.
        assert!(blocks.train(&[&recs[0].1[..]]).unwrap().is_none());
        let samples: Vec<BlockRec> = (0..4000u64).map(|n| block(1_000_000 + n)).collect();
        let infos: Vec<&[u8]> = samples.iter().map(|rec| &rec.1[..]).collect();
        let dict = blocks.train(&infos).unwrap().expect("enough to learn from");
        assert!(dict.meta.dict && !meta.dict);
        blocks.publish(dict).unwrap();
        assert!(blocks.train(&infos).unwrap().is_none());
        let recs: Vec<BlockRec> = (first + 50..first + 200).map(block).collect();
        let append = blocks.append(first + 50, &recs, LEVEL_SLOW).unwrap();
        meta = append.meta;
        assert!(meta.dict);
        blocks.publish(append).unwrap();
        check(&blocks, first, first + 199);
        check(
            &Blocks::open(&dir, meta, 1 << 20).unwrap(),
            first,
            first + 199,
        );
        // A shorter file than the manifest says is damage.
        std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join(BLOCKS_PFX))
            .unwrap()
            .set_len(32)
            .unwrap();
        assert!(Blocks::open(&dir, meta, 1 << 20).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codes_append_and_reopen() {
        let dir = dir("codes");
        // Contracts made of shared pieces, as real ones are.
        let piece = |p: u64| -> Vec<u8> {
            (0..200u64)
                .map(|b| (b.wrapping_mul(p * 2 + 1).wrapping_add(p >> 3)) as u8)
                .collect()
        };
        let code = |i: u64| -> ([u8; 32], Vec<u8>) {
            let mut hash = [0u8; 32];
            // Pairs that share their first 8 bytes.
            hash[..8].copy_from_slice(&(i / 2).to_be_bytes());
            hash[31] = i as u8;
            hash[30] = (i >> 8) as u8;
            let mut bytes = Vec::new();
            for j in 0..(i % 9) {
                bytes.extend(piece((i * 7 + j * 13) % 40));
            }
            bytes.extend_from_slice(&i.to_le_bytes()[..(i % 5) as usize]);
            (hash, bytes)
        };
        let check = |codes: &Codes, written: u64| {
            for i in 0..written {
                let (hash, bytes) = code(i);
                assert_eq!(codes.get(&hash).unwrap(), Some(bytes), "code {i}");
                assert!(codes.contains(&hash).unwrap());
            }
            assert_eq!(codes.get(&code(written + 5).0).unwrap(), None);
            assert!(!codes.contains(&[0xff; 32]).unwrap());
        };
        let mut meta = CodesMeta::default();
        let mut written = 0u64;
        for (n, level) in [(5u64, LEVEL), (0, LEVEL), (300, LEVEL_SLOW), (1, LEVEL)] {
            let codes = Codes::open(&dir, meta, 0).unwrap();
            let batch: Vec<_> = (written.saturating_sub(2)..written + n).map(code).collect();
            let append = codes
                .append(batch.iter().map(|(h, c)| (h, c.as_slice())), level)
                .unwrap();
            // Those already held are not written again.
            assert_eq!(append.meta.count, meta.count + n);
            if n > 0 {
                assert_eq!(codes.get(&code(written).0).unwrap(), None);
            }
            meta = append.meta;
            codes.publish(append);
            written += n;
            check(&codes, written);
            for save_from in [0, SAVE] {
                check(&Codes::open(&dir, meta, save_from).unwrap(), written);
            }
        }
        // A dictionary comes from the codes held, once they are many; codes
        // written before and after it are read alike.
        let codes = Codes::open(&dir, meta, SAVE).unwrap();
        assert!(codes.train_from_stored().unwrap().is_none());
        let batch: Vec<_> = (written..written + 700).map(code).collect();
        let append = codes
            .append(batch.iter().map(|(h, c)| (h, c.as_slice())), LEVEL)
            .unwrap();
        let alone = append.meta.dat_len - meta.dat_len;
        meta = append.meta;
        codes.publish(append);
        written += 700;
        let dict = codes
            .train_from_stored()
            .unwrap()
            .expect("enough to learn from");
        assert!(dict.meta.dict && dict.meta.count == meta.count);
        meta = dict.meta;
        codes.publish(dict);
        assert!(codes.train_from_stored().unwrap().is_none());
        let batch: Vec<_> = (written..written + 700).map(code).collect();
        let append = codes
            .append(batch.iter().map(|(h, c)| (h, c.as_slice())), LEVEL)
            .unwrap();
        let with_dict = append.meta.dat_len - meta.dat_len;
        assert!(
            with_dict < alone,
            "{with_dict} bytes with the dictionary, {alone} without"
        );
        meta = append.meta;
        codes.publish(append);
        written += 700;
        check(&codes, written);
        save(&codes);
        for save_from in [0, SAVE] {
            check(&Codes::open(&dir, meta, save_from).unwrap(), written);
        }
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Codes from which the tests that save the table save it: as many as a
    /// merge waits for.
    const SAVE: u64 = codemap::MERGE_MIN as u64;

    fn sample_code(i: u64) -> ([u8; 32], Vec<u8>) {
        let mut hash = [0x5au8; 32];
        hash[..8].copy_from_slice(&i.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
        let bytes = (0..400 + i % 300)
            .map(|b| (b.wrapping_mul(i % 37 * 2 + 1) >> 2) as u8)
            .collect();
        (hash, bytes)
    }

    /// Write the codes `from..to` of [`sample_code`] and publish them.
    fn add_codes(codes: &Codes, from: u64, to: u64) -> CodesMeta {
        let batch: Vec<_> = (from..to).map(sample_code).collect();
        let append = codes
            .append(batch.iter().map(|(h, c)| (h, c.as_slice())), LEVEL)
            .unwrap();
        assert_eq!(append.meta.count, to);
        let meta = append.meta;
        codes.publish(append);
        meta
    }

    /// Save the table until too few codes are left, as the store's thread does.
    fn save(codes: &Codes) {
        while codes.save(UNPACED).unwrap() {}
        assert!(!codes.save_due());
    }

    /// Codes in the saved table, being merged into it, and after those.
    fn table(codes: &Codes) -> (u64, usize, usize) {
        let tables = codes.tables().0;
        (
            tables.map.count(),
            tables.merging.len(),
            tables.recent.len(),
        )
    }

    /// The codes `0..held` of [`sample_code`] are found, and no other.
    fn check_codes(codes: &Codes, held: u64) {
        for i in 0..held {
            let (hash, bytes) = sample_code(i);
            assert_eq!(codes.get(&hash).unwrap(), Some(bytes), "code {i}");
            assert!(codes.contains(&hash).unwrap(), "code {i}");
        }
        for i in held..held + 50 {
            let hash = sample_code(i).0;
            assert_eq!(codes.get(&hash).unwrap(), None, "code {i}");
            assert!(!codes.contains(&hash).unwrap(), "code {i}");
        }
        let hashes: Vec<[u8; 32]> = (0..held + 5).map(|i| sample_code(i).0).collect();
        let many = codes.get_many(&hashes.iter().collect::<Vec<_>>()).unwrap();
        for (i, code) in many.into_iter().enumerate() {
            let want = (i as u64) < held;
            assert_eq!(code, want.then(|| sample_code(i as u64).1), "code {i}");
        }
    }

    /// The table is saved by a merge once enough codes
    /// were added, and an open reads only the codes after it.
    #[test]
    fn the_code_table_is_saved_and_an_open_reads_the_codes_after_it() {
        let dir = dir("codes-saved");
        let file = dir.join(codemap::FILE);
        let codes = Codes::open(&dir, CodesMeta::default(), SAVE).unwrap();
        assert_eq!(table(&codes), (0, 0, 0));
        assert_eq!(codes.mem_bytes(), 0);
        // Too few to save.
        add_codes(&codes, 0, 3);
        save(&codes);
        assert_eq!(table(&codes), (0, 0, 3));
        assert!(!file.exists());
        assert_eq!(codes.mem_bytes(), 3 * 16);
        add_codes(&codes, 3, 40);
        save(&codes);
        assert_eq!(table(&codes), (40, 0, 0));
        assert!(file.exists());
        check_codes(&codes, 40);
        // Of the file, the part every lookup reads is counted.
        let hot = codes.mem_bytes();
        assert!(hot > 0 && hot < std::fs::metadata(&file).unwrap().len());
        // Fewer than a merge waits for stay in memory...
        let meta = add_codes(&codes, 40, 43);
        save(&codes);
        assert_eq!(table(&codes), (40, 0, 3));
        assert_eq!(codes.mem_bytes(), hot + 3 * 16);
        check_codes(&codes, 43);
        drop(codes);
        // ...and are what an open reads of `code.idx`.
        let codes = Codes::open(&dir, meta, SAVE).unwrap();
        assert_eq!(table(&codes), (40, 0, 3));
        check_codes(&codes, 43);
        let meta = add_codes(&codes, 43, 44);
        save(&codes);
        assert_eq!(table(&codes), (44, 0, 0));
        check_codes(&codes, 44);
        drop(codes);
        let codes = Codes::open(&dir, meta, SAVE).unwrap();
        assert_eq!(table(&codes), (44, 0, 0));
        check_codes(&codes, 44);
        // Nothing but the files is left.
        drop(codes);
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                BLOCKS_DAT,
                BLOCKS_OFF,
                BLOCKS_PFX,
                CODE_DAT,
                CODE_IDX,
                codemap::FILE
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without a number to save it from the table stays in memory, however
    /// many the codes: no file, also none read that is there.
    #[test]
    fn a_code_table_that_is_not_to_be_saved_stays_in_memory() {
        let dir = dir("codes-held");
        let file = dir.join(codemap::FILE);
        let codes = Codes::open(&dir, CodesMeta::default(), 0).unwrap();
        let mut meta = codes.meta();
        for round in 0..20 {
            meta = add_codes(&codes, round * 7, round * 7 + 7);
            assert!(!codes.save_due() && !codes.save(UNPACED).unwrap());
        }
        assert_eq!(table(&codes), (0, 0, 140));
        assert_eq!(codes.mem_bytes(), 140 * 16);
        check_codes(&codes, 140);
        drop(codes);
        let codes = Codes::open(&dir, meta, 0).unwrap();
        assert_eq!(table(&codes), (0, 0, 140));
        check_codes(&codes, 140);
        drop(codes);
        assert!(!file.exists());

        // Set, for a while: the file is made at the open.
        let codes = Codes::open(&dir, meta, 100).unwrap();
        assert_eq!(table(&codes), (140, 0, 0));
        check_codes(&codes, 140);
        drop(codes);
        let saved = std::fs::read(&file).unwrap();
        // Not set any more: the file is left as it is.
        let codes = Codes::open(&dir, meta, 0).unwrap();
        assert_eq!(table(&codes), (0, 0, 140));
        let meta = add_codes(&codes, 140, 150);
        assert_eq!(table(&codes), (0, 0, 150));
        check_codes(&codes, 150);
        drop(codes);
        assert_eq!(std::fs::read(&file).unwrap(), saved);
        // Set again: it is of the first codes still.
        let codes = Codes::open(&dir, meta, 100).unwrap();
        assert_eq!(table(&codes), (140, 0, 10));
        check_codes(&codes, 150);
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The number set is that of the first save alone.
    #[test]
    fn the_code_table_is_first_saved_at_the_number_set() {
        let dir = dir("codes-first-save");
        let file = dir.join(codemap::FILE);
        let codes = Codes::open(&dir, CodesMeta::default(), 30).unwrap();
        add_codes(&codes, 0, 20);
        let meta = add_codes(&codes, 20, 29);
        save(&codes);
        assert_eq!(table(&codes), (0, 0, 29));
        check_codes(&codes, 29);
        drop(codes);
        // Nor does an open save them.
        let codes = Codes::open(&dir, meta, 30).unwrap();
        assert_eq!(table(&codes), (0, 0, 29));
        assert!(!file.exists());
        add_codes(&codes, 29, 30);
        save(&codes);
        assert_eq!(table(&codes), (30, 0, 0));
        assert!(file.exists());
        // From there on it is as many as a merge waits for.
        add_codes(&codes, 30, 33);
        save(&codes);
        assert_eq!(table(&codes), (30, 0, 3));
        let meta = add_codes(&codes, 33, 34);
        save(&codes);
        assert_eq!(table(&codes), (34, 0, 0));
        check_codes(&codes, 34);
        drop(codes);
        // A table that is there is used, and added to, below the number.
        let codes = Codes::open(&dir, meta, 1000).unwrap();
        assert_eq!(table(&codes), (34, 0, 0));
        let meta = add_codes(&codes, 34, 38);
        save(&codes);
        assert_eq!(table(&codes), (38, 0, 0));
        check_codes(&codes, 38);
        drop(codes);
        // As many as the number set and no table: an open saves them.
        std::fs::remove_file(&file).unwrap();
        let codes = Codes::open(&dir, meta, 39).unwrap();
        assert_eq!(table(&codes), (0, 0, 38));
        drop(codes);
        let codes = Codes::open(&dir, meta, 38).unwrap();
        assert_eq!(table(&codes), (38, 0, 0));
        check_codes(&codes, 38);
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The saved table is derived: one that is missing, damaged, of more
    /// codes than the manifest has or of other codes is built again from
    /// `code.idx`.
    #[test]
    fn a_code_table_that_cannot_be_used_is_built_again() {
        let dir = dir("codes-rebuilt");
        let file = dir.join(codemap::FILE);
        let codes = Codes::open(&dir, CodesMeta::default(), SAVE).unwrap();
        let meta50 = add_codes(&codes, 0, 50);
        save(&codes);
        let meta60 = add_codes(&codes, 50, 60);
        save(&codes);
        assert_eq!(table(&codes), (60, 0, 0));
        drop(codes);
        let good = std::fs::read(&file).unwrap();

        // Missing: as in an archive written before there was one.
        std::fs::remove_file(&file).unwrap();
        let codes = Codes::open(&dir, meta60, SAVE).unwrap();
        assert_eq!(table(&codes), (60, 0, 0));
        check_codes(&codes, 60);
        drop(codes);
        assert_eq!(std::fs::read(&file).unwrap(), good);

        // Damaged.
        let mut bad = good.clone();
        let at = bad.len() - 5;
        bad[at] ^= 0x04;
        std::fs::write(&file, &bad).unwrap();
        let codes = Codes::open(&dir, meta60, SAVE).unwrap();
        assert_eq!(table(&codes), (60, 0, 0));
        check_codes(&codes, 60);
        drop(codes);
        assert_eq!(std::fs::read(&file).unwrap(), good);

        // Of other codes: the record it ends at is not the one `code.idx`
        // has there (past the 8 bytes of the hash the table has).
        let idx = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(CODE_IDX))
            .unwrap();
        let at = 59 * CODE_ENTRY + 20;
        let mut b = [0u8; 1];
        idx.read_exact_at(&mut b, at).unwrap();
        idx.write_all_at(&[b[0] ^ 0x01], at).unwrap();
        let codes = Codes::open(&dir, meta60, SAVE).unwrap();
        assert_eq!(table(&codes), (60, 0, 0));
        assert_eq!(codes.tables().0.map.last()[20], b[0] ^ 0x01);
        check_codes(&codes, 60);
        drop(codes);
        assert_ne!(std::fs::read(&file).unwrap(), good);
        idx.write_all_at(&b, at).unwrap();

        // Of more codes than the manifest has: the files are cut to it.
        std::fs::write(&file, &good).unwrap();
        let codes = Codes::open(&dir, meta50, SAVE).unwrap();
        assert_eq!(table(&codes), (50, 0, 0));
        check_codes(&codes, 50);
        add_codes(&codes, 50, 60);
        save(&codes);
        assert_eq!(table(&codes), (60, 0, 0));
        check_codes(&codes, 60);
        drop(codes);

        // Few codes with no table are held in memory until a merge saves
        // them; a new store directory has no table of an old one.
        create(&dir).unwrap();
        assert!(!file.exists());
        let codes = Codes::open(&dir, CodesMeta::default(), SAVE).unwrap();
        let meta = add_codes(&codes, 0, 3);
        drop(codes);
        let codes = Codes::open(&dir, meta, SAVE).unwrap();
        assert_eq!(table(&codes), (0, 0, 3));
        check_codes(&codes, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A merge that cannot write its file leaves its codes in memory, where
    /// they are found, and the next one waits for more codes.
    #[test]
    fn a_code_table_merge_that_fails_keeps_its_codes_in_memory() {
        let dir = dir("codes-merge-fails");
        let codes = Codes::open(&dir, CodesMeta::default(), 10).unwrap();
        // The files stay open; nothing new can be made beside them.
        std::fs::remove_dir_all(&dir).unwrap();
        add_codes(&codes, 0, 10);
        assert!(codes.save(UNPACED).is_err());
        assert_eq!(table(&codes), (0, 0, 10));
        assert_eq!(
            codes.state.read().unwrap().retry_at,
            10 + codemap::MERGE_MIN
        );
        check_codes(&codes, 10);
        // Not tried again at once.
        add_codes(&codes, 10, 13);
        assert!(!codes.save(UNPACED).unwrap());
        assert_eq!(table(&codes), (0, 0, 13));
        // Tried again with more codes: it fails again, and they are all
        // kept, the older runs before the newer.
        add_codes(&codes, 13, 14);
        assert!(codes.save(UNPACED).is_err());
        assert_eq!(table(&codes), (0, 0, 14));
        assert_eq!(
            codes.state.read().unwrap().retry_at,
            14 + codemap::MERGE_MIN
        );
        check_codes(&codes, 14);
        // And saved once it can be.
        std::fs::create_dir_all(&dir).unwrap();
        add_codes(&codes, 14, 18);
        save(&codes);
        assert_eq!(table(&codes), (18, 0, 0));
        assert_eq!(codes.state.read().unwrap().retry_at, 0);
        check_codes(&codes, 18);
        assert!(dir.join(codemap::FILE).exists());
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The saved table is damaged while it is in use. Lookups may miss a
    /// code of it then, as they read it unchecked; the next merge finds it
    /// and has the table built again, also when that takes several tries.
    #[test]
    fn a_code_table_damaged_in_use_is_built_again_by_the_next_merge() {
        for fails in [false, true] {
            let dir = dir("codes-damaged-in-use");
            let codes = Codes::open(&dir, CodesMeta::default(), SAVE).unwrap();
            add_codes(&codes, 0, 40);
            save(&codes);
            assert_eq!(table(&codes), (40, 0, 0));
            // The lowest bit of the hash prefix of the 21st entry: they are
            // in order still.
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join(codemap::FILE))
                .unwrap();
            let at = file.metadata().unwrap().len() - 20 * 16;
            let mut b = [0u8; 8];
            file.read_exact_at(&mut b, at).unwrap();
            let p = u64::from_le_bytes(b);
            file.write_all_at(&(p ^ 1).to_le_bytes(), at).unwrap();
            let hit = (0..40).find(|&i| prefix(&sample_code(i).0) == p).unwrap();
            assert_eq!(codes.get(&sample_code(hit).0).unwrap(), None);
            assert!(!codes.save_overdue());

            let meta = add_codes(&codes, 40, 44);
            if fails {
                // It is found, and the build is stopped.
                let read = std::cell::Cell::new(0);
                let stopped = codes.save(&|_| {
                    read.set(read.get() + 1);
                    if codes.save_overdue() {
                        return Err(corrupt("stopped"));
                    }
                    Ok(())
                });
                assert!(stopped.is_err() && read.get() >= 2);
                assert_eq!(table(&codes), (40, 0, 4));
                // The next one does not wait for the lookups.
                assert!(codes.save_overdue());
                assert!(!codes.save_due());
                add_codes(&codes, 44, 48);
            }
            let held = codes.meta().count;
            save(&codes);
            assert_eq!(table(&codes), (held, 0, 0));
            assert!(!codes.save_overdue());
            check_codes(&codes, held);
            drop(codes);
            if !fails {
                // As one that was never damaged.
                let codes = Codes::open(&dir, meta, SAVE).unwrap();
                assert_eq!(table(&codes), (44, 0, 0));
                check_codes(&codes, 44);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// A merge may wait for the lookups to calm down until the codes in
    /// memory are twice as many as start one.
    #[test]
    fn a_code_table_merge_is_overdue_at_twice_the_codes_that_start_it() {
        let dir = dir("codes-overdue");
        let codes = Codes::open(&dir, CodesMeta::default(), 10).unwrap();
        add_codes(&codes, 0, 10);
        assert!(codes.save_due() && !codes.save_overdue());
        add_codes(&codes, 10, 19);
        assert!(!codes.save_overdue());
        add_codes(&codes, 19, 20);
        assert!(codes.save_overdue());
        // Also those added while one goes on count.
        save(&codes);
        assert_eq!(table(&codes), (20, 0, 0));
        assert!(!codes.save_overdue());
        add_codes(&codes, 20, 24);
        let added = std::cell::Cell::new(24);
        codes
            .save(&|_| {
                if added.get() < 28 {
                    assert!(!codes.save_overdue());
                    add_codes(&codes, added.get(), added.get() + 4);
                    added.set(added.get() + 4);
                }
                assert!(codes.save_overdue());
                Ok(())
            })
            .unwrap();
        assert_eq!(table(&codes), (24, 0, 4));
        assert!(codes.save_due() && !codes.save_overdue());
        check_codes(&codes, 28);
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Lookups go on while codes are added and the table is merged: a code
    /// that was published is found at every moment.
    #[test]
    fn codes_are_found_while_the_table_is_merged() {
        for save_from in [0, SAVE] {
            find_codes_while_adding(save_from);
        }
    }

    fn find_codes_while_adding(save_from: u64) {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let dir = dir("codes-merging");
        let codes = Codes::open(&dir, CodesMeta::default(), save_from).unwrap();
        let published = AtomicU64::new(0);
        let (added, done) = (AtomicBool::new(false), AtomicBool::new(false));
        let mut written = 0u64;
        std::thread::scope(|scope| {
            // Ends the readers however the scope ends, so that a failed check
            // fails the test instead of hanging it.
            struct Done<'a>(&'a AtomicBool);
            impl Drop for Done<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
            let _done = Done(&done);
            let saver = scope.spawn(|| loop {
                let last = added.load(Ordering::Relaxed);
                while codes.save(UNPACED).unwrap() {}
                if last {
                    break;
                }
            });
            for reader in 0..3u64 {
                let (codes, published, done) = (&codes, &published, &done);
                scope.spawn(move || {
                    let mut r = reader + 1;
                    while !done.load(Ordering::Relaxed) {
                        let held = published.load(Ordering::Relaxed);
                        r = r
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1_442_695_040_888_963_407);
                        if held == 0 {
                            continue;
                        }
                        let i = (r >> 33) % held;
                        let (hash, bytes) = sample_code(i);
                        assert_eq!(codes.get(&hash).unwrap(), Some(bytes), "code {i}");
                        assert!(codes.contains(&hash).unwrap(), "code {i}");
                        // One that is never written.
                        let absent = sample_code((1 << 40) + i).0;
                        assert!(!codes.contains(&absent).unwrap());
                    }
                });
            }
            for round in 0..60u64 {
                let n = 1 + round * 7 % 23;
                add_codes(&codes, written, written + n);
                written += n;
                published.store(written, Ordering::Relaxed);
            }
            added.store(true, Ordering::Relaxed);
            saver.join().unwrap();
        });
        let (saved, merging, recent) = table(&codes);
        assert_eq!(saved + (merging + recent) as u64, written);
        assert_eq!(saved > 0, save_from > 0);
        assert_eq!(merging, 0);
        check_codes(&codes, written);
        let meta = codes.meta();
        drop(codes);
        let codes = Codes::open(&dir, meta, save_from).unwrap();
        assert_eq!(table(&codes).0 + table(&codes).2 as u64, written);
        check_codes(&codes, written);
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An archive that was never reopened has its codes in the part of the
    /// table not sorted yet: the dictionary is learnt from them too.
    #[test]
    fn the_code_dictionary_is_learnt_from_codes_just_written() {
        let dir = dir("codes-young");
        let codes = Codes::open(&dir, CodesMeta::default(), 0).unwrap();
        let batch: Vec<_> = (0..CODE_DICT_AFTER + 100).map(sample_code).collect();
        let append = codes
            .append(batch.iter().map(|(h, c)| (h, c.as_slice())), LEVEL)
            .unwrap();
        codes.publish(append);
        let dict = codes
            .train_from_stored()
            .unwrap()
            .expect("the codes written are enough to learn from");
        assert!(dict.meta.dict);
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A code is not taken from a place that holds another: an index entry
    /// that points elsewhere is an error, not a missing code.
    #[test]
    fn a_code_index_that_points_elsewhere_is_an_error() {
        let dir = dir("side-damage");
        let codes = Codes::open(&dir, CodesMeta::default(), SAVE).unwrap();
        let batch: Vec<_> = (0..50).map(sample_code).collect();
        let append = codes
            .append(batch.iter().map(|(h, c)| (h, c.as_slice())), LEVEL)
            .unwrap();
        let meta = append.meta;
        codes.publish(append);
        drop(codes);
        // The offset of the fourth code.
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join(CODE_IDX))
            .unwrap();
        let at = 3 * CODE_ENTRY + 33;
        let mut b = [0u8; 1];
        f.read_exact_at(&mut b, at).unwrap();
        f.write_all_at(&[b[0] ^ 0x10], at).unwrap();
        // The table lookups go by is built from the index again.
        let _ = std::fs::remove_file(dir.join(codemap::FILE));
        let codes = Codes::open(&dir, meta, SAVE).unwrap();
        assert_eq!(table(&codes), (50, 0, 0));
        assert!(codes.get(&sample_code(3).0).is_err());
        assert_eq!(
            codes.get(&sample_code(4).0).unwrap(),
            Some(sample_code(4).1)
        );
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocks_append_parallel_matches_serial() {
        let (serial_dir, par_dir) = (dir("blocks-serial"), dir("blocks-par"));
        let samples: Vec<BlockRec> = (0..2000u64).map(|n| block(50_000 + n)).collect();
        let infos: Vec<&[u8]> = samples.iter().map(|rec| &rec.1[..]).collect();
        for (d, threads) in [(&serial_dir, 1usize), (&par_dir, 4usize)] {
            let blocks = Blocks::open(d, BlocksMeta::default(), 1 << 20).unwrap();
            let dict = blocks.train(&infos).unwrap().unwrap();
            blocks.publish(dict).unwrap();
            let mut next = 100u64;
            for count in [7u64, 1500, 1200, 19] {
                let recs: Vec<BlockRec> = (next..next + count).map(block).collect();
                let append = blocks.append_parallel(next, &recs, LEVEL, threads).unwrap();
                blocks.publish(append).unwrap();
                next += count;
            }
            check(&blocks, 100, next - 1);
        }
        for name in [BLOCKS_DAT, BLOCKS_OFF, BLOCKS_PFX] {
            assert_eq!(
                std::fs::read(serial_dir.join(name)).unwrap(),
                std::fs::read(par_dir.join(name)).unwrap(),
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&serial_dir);
        let _ = std::fs::remove_dir_all(&par_dir);
    }

    #[test]
    fn blocks_offsets_mmap_remap_and_cut() {
        let dir = dir("blocks-mmap");
        let blocks = Blocks::open(&dir, BlocksMeta::default(), 1 << 20).unwrap();
        assert_eq!(blocks.mem_bytes(), 0);

        // Two full chunks (< REMAP_CHUNKS = 4): held in `tail_offsets`.
        let recs1: Vec<BlockRec> = (10..42u64).map(block).collect();
        let app1 = blocks.append(10, &recs1, LEVEL).unwrap();
        blocks.publish(app1).unwrap();
        assert!(blocks.mem_bytes() > 0);
        check(&blocks, 10, 41);

        // Two more full chunks + tail (>= REMAP_CHUNKS): remaps `blocks.off`
        // and shrinks `tail_offsets` back to zero heap bytes.
        let recs2: Vec<BlockRec> = (42..80u64).map(block).collect();
        let app2 = blocks.append(42, &recs2, LEVEL).unwrap();
        let meta = app2.meta;
        blocks.publish(app2).unwrap();
        assert_eq!(blocks.mem_bytes(), 0);
        check(&blocks, 10, 79);

        // Reopen maps all committed full chunks directly with zero heap bytes.
        let reopened = Blocks::open(&dir, meta, 1 << 20).unwrap();
        assert_eq!(reopened.mem_bytes(), 0);
        check(&reopened, 10, 79);

        // Cut across chunk boundaries unmaps before truncating and remaps cleanly.
        let cut = reopened.cut(30).unwrap();
        reopened.publish(cut).unwrap();
        assert_eq!(reopened.mem_bytes(), 0);
        check(&reopened, 10, 30);

        // Cut down to zero full chunks (< 16 blocks).
        let cut_tiny = reopened.cut(15).unwrap();
        reopened.publish(cut_tiny).unwrap();
        assert_eq!(reopened.mem_bytes(), 0);
        check(&reopened, 10, 15);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codes_get_many_matches_scalar_get_across_duplicates_misses_and_parallel_batches() {
        for save_from in [0, SAVE] {
            get_many_matches_get(save_from);
        }
    }

    fn get_many_matches_get(save_from: u64) {
        let dir = dir("codes-many");
        let codes = Codes::open(&dir, CodesMeta::default(), save_from).unwrap();

        let mut stored: Vec<([u8; 32], Vec<u8>)> = (0..24u64)
            .map(|i| {
                let mut h = [0u8; 32];
                h[..8].copy_from_slice(&(i / 2).to_be_bytes()); // deliberate 8-byte prefix collisions!
                h[24..].copy_from_slice(&i.to_be_bytes());
                let body: Vec<u8> = (0..(128 + (i as usize) * 37))
                    .map(|j| ((i as usize * 131 + j * 17) & 0xff) as u8)
                    .collect();
                (h, body)
            })
            .collect();

        // First half in the files before the reopen (in the saved table or
        // read from `code.idx`), second half added after it.
        let first_refs: Vec<(&[u8; 32], &[u8])> = stored[..12]
            .iter()
            .map(|(h, b)| (h, b.as_slice()))
            .collect();
        let app1 = codes.append(first_refs, LEVEL).unwrap();
        let meta1 = app1.meta;
        codes.publish(app1);

        let reopened = Codes::open(&dir, meta1, save_from).unwrap();
        let second_refs: Vec<(&[u8; 32], &[u8])> = stored[12..]
            .iter()
            .map(|(h, b)| (h, b.as_slice()))
            .collect();
        let app2 = reopened.append(second_refs, LEVEL).unwrap();
        reopened.publish(app2);

        // Add missing hashes (including one colliding on an existing 8-byte prefix).
        let mut missing_colliding = stored[0].0;
        missing_colliding[31] ^= 0xff;
        stored.push((missing_colliding, Vec::new()));
        stored.push(([0xee; 32], Vec::new()));

        let mut query_hashes: Vec<&[u8; 32]> = Vec::new();
        for idx in [
            23, 0, 12, 5, 24, 0, 19, 1, 25, 12, 7, 18, 3, 22, 14, 9, 2, 15, 24, 11,
        ] {
            query_hashes.push(&stored[idx].0);
        }

        assert!(reopened.get_many(&[]).unwrap().is_empty());
        assert_eq!(
            reopened.get_many(&[query_hashes[0]]).unwrap(),
            vec![reopened.get(query_hashes[0]).unwrap()]
        );
        // Small batch, mixed coalesced/non-coalesced batch, and >64 heap-fallback batch.
        let mut large_batch = Vec::with_capacity(80);
        for round in 0..4usize {
            for (idx, &h) in query_hashes.iter().enumerate() {
                large_batch.push(if (round + idx) % 5 == 0 {
                    &stored[(idx * 3) % stored.len()].0
                } else {
                    h
                });
            }
        }
        assert!(large_batch.len() > STACK_CODE_BATCH);
        for slice in [
            &query_hashes[..3],
            query_hashes.as_slice(),
            large_batch.as_slice(),
        ] {
            let expected: Vec<Option<Vec<u8>>> =
                slice.iter().map(|h| reopened.get(h).unwrap()).collect();
            let got = reopened.get_many(slice).unwrap();
            assert_eq!(got, expected);
        }

        drop(reopened);
        drop(codes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compress_codes_with_prepared_dict_at_slow_level_round_trips_with_checksum() {
        let piece = |p: u64| -> Vec<u8> {
            (0..160u64)
                .map(|b| (b.wrapping_mul(p * 2 + 1).wrapping_add(p >> 2)) as u8)
                .collect()
        };
        let make_code = |i: u64| -> Vec<u8> {
            let mut bytes = Vec::with_capacity(640);
            for j in 0..4u64 {
                bytes.extend(piece((i * 7 + j * 13) % 32));
            }
            bytes.extend_from_slice(&i.to_le_bytes());
            bytes
        };

        let samples: Vec<Vec<u8>> = (0..400u64).map(make_code).collect();
        let sample_refs: Vec<&[u8]> = samples.iter().map(Vec::as_slice).collect();
        let raw_dict = train_dict(&sample_refs, CODE_DICT_BYTES);
        assert!(
            !raw_dict.is_empty(),
            "trained dictionary must be non-empty for prepared-dict test"
        );
        let dict = Dict::new(1, raw_dict);

        let inputs: Vec<Vec<u8>> = (1000..1096u64).map(make_code).collect();
        assert!(inputs.len() >= 80);
        let input_refs: Vec<&[u8]> = inputs.iter().map(Vec::as_slice).collect();

        let frames = compress_codes(&input_refs, &dict, LEVEL_SLOW).unwrap();
        assert_eq!(frames.len(), inputs.len());

        for (idx, (raw, frame)) in inputs.iter().zip(&frames).enumerate() {
            assert_eq!(
                zstd_safe::get_frame_content_size(frame).expect("valid frame content size"),
                Some(raw.len() as u64),
                "frame {idx} content size mismatch"
            );
            assert!(
                frame.len() >= 5 && (frame[4] & 0x04) != 0,
                "frame {idx} missing zstd content checksum flag"
            );
            let decoded = decompress_frame(frame, &dict, MAX_RAW, "archive v4 code").unwrap();
            assert_eq!(&decoded, raw, "frame {idx} decompressed mismatch");
        }

        // Flipping the trailing checksum byte must fail decompression.
        let mut damaged = frames[0].clone();
        *damaged.last_mut().unwrap() ^= 0xff;
        assert!(decompress_frame(&damaged, &dict, MAX_RAW, "archive v4 code").is_err());
    }
}
