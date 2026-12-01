//! RocksDB implementation of the database.
//!
//! Data is stored in the following format:
//! ```text
//! +-------------------------+--------------------------------------+-------------------------+
//! |  LatestBlockHash        |  BlockHashToBlockInfo (only latest)  |  BlockNumToBlockHash    |
//! +-------------------------+--------------------------------------+-------------------------+
//! |  AddressToAccount       |  AddressToStorage                    |  HashToCode             |
//! +-------------------------+--------------------------------------+-------------------------+
//! ```
//! The `LatestBlockHash` column family stores the latest block hash.
//! The `BlockHashToBlockInfo` column family stores the block hash to block info maps.
//! The `BlockNumToBlockHash` column family stores the block number to block hash maps.
//! The `AddressToAccount` column family stores the address to account maps.
//! The `AddressToStorage` column family stores the (address,index) to storage maps.
//! The `HashToCode` column family stores the code hash to code maps.
//! All [`U256`] are big-endian encoded.

use crate::db::{BlockIterator, LatestStateDBIterator, StateDBProvider, StateDBRead, StateDBWrite};
use crate::db_impl::error::Error;
use crate::metrics::STORAGE_METRICS;
use alloy_rlp::{Decodable, Encodable};
use leafage_evm_types::{
    BlockId, BlockInfo, BlockNumberOrTag, Bytes, NewAccount, SlimAccount, H256, KECCAK256_EMPTY,
    U256,
};
use rocksdb::{
    BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, Options, ReadOptions,
    WriteBatch, DB,
};
use std::path::PathBuf;

use crate::db_impl::rocksdb_impl::sst::ingest_external_file_options;
use serde_json::{from_slice, to_vec};
use std::env;
use std::fmt::Display;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;
use tracing::info;

#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum StorageTypeColumn {
    LatestBlockHash = 1,
    // block hash -> block info
    BlockHashToBlockInfo = 2,
    // block num -> block hash
    BlockNumToBlockHash = 3,
    // address -> account
    AddressToAccount = 4,
    // address || storage index -> storage
    AddressToStorage = 5,
    // code hash -> code
    HashToCode = 6,
}

#[inline]
fn rocksdb_read_options() -> ReadOptions {
    let mut read_options = ReadOptions::default();
    read_options.set_verify_checksums(false);
    read_options
}

/// The value a state DB stores for an account. Shared by the write path and the
/// bulk loader so the two encodings cannot drift apart.
#[inline]
pub(crate) fn state_account_value(account: NewAccount) -> Vec<u8> {
    let slim: SlimAccount = account.into();
    let mut bytes = Vec::new();
    slim.encode(&mut bytes);
    bytes
}

/// The key a state DB stores a storage slot under: address ‖ index.
#[inline]
pub(crate) fn state_storage_key(address: H256, index: H256) -> [u8; 64] {
    let mut key = [0u8; 64];
    key[..32].copy_from_slice(address.as_slice());
    key[32..].copy_from_slice(index.as_slice());
    key
}

/// The key a state DB stores a block hash under: the block number, 32-byte
/// big-endian, so the CF is ordered by height.
#[inline]
pub(crate) fn state_block_num_key(block_num: u64) -> [u8; 32] {
    U256::from(block_num).to_be_bytes()
}

/// SstFileWriter options for the state column families. The filter policy
/// matches [`rocksdb_column_options`], so an ingested file answers point
/// lookups from its bloom instead of a disk read; without it the whole
/// migrated database would read cold until compaction rewrote every file.
pub(crate) fn state_sst_writer_options() -> Options {
    let mut opts = Options::default();
    let mut block_opts = BlockBasedOptions::default();
    block_opts.set_bloom_filter(10.0, false);
    opts.set_block_based_table_factory(&block_opts);
    opts
}

/// A column family the bulk loader fills. These are the ones a migration
/// rewrites wholesale in ascending key order; everything else a state DB holds
/// is a handful of records the batch path writes.
#[derive(Debug, Clone, Copy)]
pub enum BulkColumn {
    Account,
    Storage,
    Code,
    BlockHash,
}

impl BulkColumn {
    fn column(self) -> StorageTypeColumn {
        match self {
            BulkColumn::Account => StorageTypeColumn::AddressToAccount,
            BulkColumn::Storage => StorageTypeColumn::AddressToStorage,
            BulkColumn::Code => StorageTypeColumn::HashToCode,
            BulkColumn::BlockHash => StorageTypeColumn::BlockNumToBlockHash,
        }
    }
}

#[inline]
fn decode_slim_account(address: H256, raw: &[u8]) -> NewAccount {
    let mut raw_slice = raw;
    let account = SlimAccount::decode(&mut raw_slice).unwrap();
    NewAccount {
        address,
        balance: account.balance,
        nonce: account.nonce,
        code_hash: if account.code_hash.is_zero() {
            KECCAK256_EMPTY.0.into()
        } else {
            account.code_hash
        },
    }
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
        }
    }
}

impl Display for StorageTypeColumn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_display())
    }
}

#[derive(Debug)]
pub struct DataBase {
    db: DB,
    _cols: Vec<(StorageTypeColumn, NonNull<ColumnFamily>)>,
}

unsafe impl Send for DataBase {}
unsafe impl Sync for DataBase {}

impl crate::tempo_projection::ProjectionSlots for DataBase {
    fn projection_slots(&self) -> Result<Vec<(H256, U256)>, Error> {
        let address = crate::tempo_projection::NAMESPACE;
        let cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let mode = rocksdb::IteratorMode::From(address.as_slice(), rocksdb::Direction::Forward);
        let mut slots = Vec::new();
        for row in self.db.iterator_cf_opt(cf, rocksdb_read_options(), mode) {
            let (key, value) = row?;
            if !key.starts_with(address.as_slice()) {
                break;
            }
            if key.len() != 64 || value.len() != 32 {
                return Err(Error::UnSupported("invalid snapshot storage row".into()));
            }
            let value = U256::from_be_slice(&value);
            if !value.is_zero() {
                slots.push((H256::from_slice(&key[32..]), value));
            }
        }
        Ok(slots)
    }
}

impl StateDBRead for DataBase {
    fn read_block_hash(&self, block_num: u64) -> Result<H256, Error> {
        let start = std::time::Instant::now();
        let block_num_to_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        let block_num_bytes: [u8; 32] = U256::from(block_num).to_be_bytes();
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

    fn read_block_info(&self, block_hash: H256) -> Result<Option<BlockInfo>, Error> {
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
        if block_info_bytes.is_none() {
            return Ok(None);
        }
        let block_info_bytes = block_info_bytes.unwrap();
        let block_info_slice = block_info_bytes.as_ref();
        let block_info = from_slice::<BlockInfo>(block_info_slice)?;
        Ok(Some(block_info))
    }

    fn read_latest_block_hash(&self) -> Result<H256, Error> {
        let start = std::time::Instant::now();
        let latest_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
            .unwrap();
        let block_hash_bytes = self.db.get_cf_opt(
            latest_block_hash_cf,
            [1u8].to_vec(),
            &rocksdb_read_options(),
        )?;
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

    fn read_account(&self, address: H256) -> Result<Option<NewAccount>, Error> {
        let start = std::time::Instant::now();
        let address_to_account_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
            .unwrap();
        let address_bytes: [u8; 32] = address.into();
        let raw_account_bytes = self.db.get_pinned_cf_opt(
            address_to_account_cf,
            address_bytes,
            &rocksdb_read_options(),
        )?;
        STORAGE_METRICS
            .read_account_latency
            .record(start.elapsed().as_secs_f64());
        if raw_account_bytes.is_none() {
            return Ok(None);
        }
        let raw_account_bytes = raw_account_bytes.unwrap();
        Ok(Some(decode_slim_account(
            address,
            raw_account_bytes.as_ref(),
        )))
    }

    fn read_storage(&self, address: H256, key: H256) -> Result<U256, Error> {
        let start = std::time::Instant::now();
        let address_to_storage_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let address_bytes: [u8; 32] = address.into();
        let key_bytes: [u8; 32] = key.into();
        let value_bytes = self.db.get_pinned_cf_opt(
            address_to_storage_cf,
            [address_bytes.as_ref(), &key_bytes].concat(),
            &rocksdb_read_options(),
        )?;
        STORAGE_METRICS
            .read_storage_latency
            .record(start.elapsed().as_secs_f64());
        if value_bytes.is_none() {
            return Ok(U256::ZERO);
        }
        let value_bytes = value_bytes.unwrap();
        let value = U256::from_be_slice(value_bytes.as_ref());
        Ok(value)
    }

    fn read_code(&self, code_hash: H256) -> Result<Option<Bytes>, Error> {
        let start = std::time::Instant::now();
        let address_to_code_cf = self
            .db
            .cf_handle(StorageTypeColumn::HashToCode.to_str())
            .unwrap();
        let code_hash_bytes: [u8; 32] = code_hash.into();
        let code =
            self.db
                .get_cf_opt(address_to_code_cf, code_hash_bytes, &rocksdb_read_options())?;
        STORAGE_METRICS
            .read_code_latency
            .record(start.elapsed().as_secs_f64());
        if code.is_none() {
            return Ok(None);
        }
        Ok(Some(Bytes::from(code.unwrap())))
    }

    // Batched point reads over one CF, backed by RocksDB MultiGet: one
    // FFI round trip sharing a single superversion, so keys within a
    // call see a consistent base. The scalar per-read histograms are
    // skipped on purpose — one batch sample would skew them; each call
    // records one sample in its own `read_*_many_latency` histogram,
    // whoever the caller is (blockx_stateReadBatch, multicall
    // prefetch, ...).
    fn read_account_many(&self, addresses: &[H256]) -> Result<Vec<Option<NewAccount>>, Error> {
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let start = std::time::Instant::now();
        let address_to_account_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
            .unwrap();
        let keys: Vec<[u8; 32]> = addresses.iter().map(|address| (*address).into()).collect();
        let raw = self.db.batched_multi_get_cf_opt(
            address_to_account_cf,
            keys.iter(),
            false,
            &rocksdb_read_options(),
        );
        let mut out = Vec::with_capacity(addresses.len());
        for (address, value) in addresses.iter().zip(raw) {
            out.push(value?.map(|bytes| decode_slim_account(*address, bytes.as_ref())));
        }
        STORAGE_METRICS
            .read_account_many_latency
            .record(start.elapsed().as_secs_f64());
        Ok(out)
    }

    fn read_code_many(&self, code_hashes: &[H256]) -> Result<Vec<Option<Bytes>>, Error> {
        if code_hashes.is_empty() {
            return Ok(Vec::new());
        }
        let start = std::time::Instant::now();
        let hash_to_code_cf = self
            .db
            .cf_handle(StorageTypeColumn::HashToCode.to_str())
            .unwrap();
        let keys: Vec<[u8; 32]> = code_hashes.iter().map(|hash| (*hash).into()).collect();
        let raw = self.db.batched_multi_get_cf_opt(
            hash_to_code_cf,
            keys.iter(),
            false,
            &rocksdb_read_options(),
        );
        let mut out = Vec::with_capacity(code_hashes.len());
        for value in raw {
            out.push(value?.map(|bytes| Bytes::from(bytes.as_ref().to_vec())));
        }
        STORAGE_METRICS
            .read_code_many_latency
            .record(start.elapsed().as_secs_f64());
        Ok(out)
    }

    fn read_storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Error> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let start = std::time::Instant::now();
        let address_to_storage_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let raw_keys: Vec<[u8; 64]> = keys
            .iter()
            .map(|(address, key)| {
                let mut raw = [0u8; 64];
                raw[..32].copy_from_slice(address.as_slice());
                raw[32..].copy_from_slice(key.as_slice());
                raw
            })
            .collect();
        let raw = self.db.batched_multi_get_cf_opt(
            address_to_storage_cf,
            raw_keys.iter(),
            false,
            &rocksdb_read_options(),
        );
        let mut out = Vec::with_capacity(keys.len());
        for value in raw {
            out.push(match value? {
                Some(bytes) => U256::from_be_slice(bytes.as_ref()),
                None => U256::ZERO,
            });
        }
        STORAGE_METRICS
            .read_storage_many_latency
            .record(start.elapsed().as_secs_f64());
        Ok(out)
    }

    fn supports_batched_reads(&self) -> bool {
        true
    }
}

impl StateDBWrite for DataBase {
    type DBWriteBatch = WriteBatch;
    fn prepare_write_batch(&self) -> Result<WriteBatch, Error> {
        Ok(WriteBatch::default())
    }
    fn write_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_num: u64,
        block_hash: H256,
    ) -> Result<(), Error> {
        let block_num_to_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        let block_hash_bytes: [u8; 32] = block_hash.into();
        batch.put_cf(
            block_num_to_block_hash_cf,
            state_block_num_key(block_num),
            block_hash_bytes,
        );
        Ok(())
    }

    fn write_block_info(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_info: BlockInfo,
    ) -> Result<(), Error> {
        let block_hash_to_block_info_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
            .unwrap();
        batch.delete_cf(
            block_hash_to_block_info_cf,
            block_info.header.parent_hash.as_slice(),
        );
        let block_info_bytes = to_vec(&block_info)?;
        let block_hash = block_info.header.hash;
        batch.put_cf(
            block_hash_to_block_info_cf,
            block_hash.as_slice(),
            block_info_bytes,
        );
        Ok(())
    }

    fn write_account(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        _block_num: u64,
        raw_account: Option<NewAccount>,
    ) -> Result<(), Error> {
        let address_to_account_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
            .unwrap();
        let address_bytes = address.as_slice();
        if let Some(raw_account) = raw_account {
            batch.put_cf(
                address_to_account_cf,
                address_bytes,
                state_account_value(raw_account),
            );
        } else {
            batch.delete_cf(address_to_account_cf, address_bytes);
        }
        Ok(())
    }

    fn write_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        key: H256,
        _block_num: u64,
        value: U256,
    ) -> Result<(), Error> {
        let address_to_storage_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let address_bytes = address.as_slice();
        let key_bytes: [u8; 32] = key.into();
        if value == U256::ZERO {
            batch.delete_cf(address_to_storage_cf, [address_bytes, &key_bytes].concat());
            return Ok(());
        } else {
            let value_bytes: [u8; 32] = value.to_be_bytes();
            batch.put_cf(
                address_to_storage_cf,
                [address_bytes, &key_bytes].concat(),
                value_bytes,
            );
        }
        Ok(())
    }

    fn write_code(
        &self,
        batch: &mut Self::DBWriteBatch,
        code_hash: H256,
        code: Bytes,
    ) -> Result<(), Error> {
        let address_to_code_cf = self
            .db
            .cf_handle(StorageTypeColumn::HashToCode.to_str())
            .unwrap();
        let code_hash_bytes = code_hash.as_slice();
        batch.put_cf(address_to_code_cf, code_hash_bytes, code);
        Ok(())
    }

    fn write_latest_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_hash: H256,
    ) -> Result<(), Error> {
        let latest_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
            .unwrap();
        batch.put_cf(latest_block_hash_cf, [1u8].to_vec(), block_hash.as_slice());
        Ok(())
    }

    fn commit(&self, batch: Self::DBWriteBatch) -> Result<(), Error> {
        self.db.write(batch)?;
        Ok(())
    }
}

#[inline]
fn rocksdb_column_options(shared_cache: &Cache) -> Options {
    let mut cf_opts = Options::default();
    cf_opts.set_max_total_wal_size(1 << 28); // e.g., 256MB
    cf_opts.set_keep_log_file_num(2);
    cf_opts.set_level_compaction_dynamic_level_bytes(true);
    let mut block_opts = BlockBasedOptions::default();

    // Use the shared cache for this column family
    block_opts.set_block_cache(shared_cache);
    block_opts.set_cache_index_and_filter_blocks(true);
    block_opts.set_pin_l0_filter_and_index_blocks_in_cache(true);
    block_opts.set_pin_top_level_index_and_filter(true);
    block_opts.set_bloom_filter(10.0, false);
    cf_opts.set_block_based_table_factory(&block_opts);
    cf_opts.optimize_level_style_compaction(1 << 28); // e.g., 256MB
    cf_opts.set_max_compaction_bytes(2 * 1024 * 1024 * 1024); // 2GB
                                                              // Disable TTL-based compaction to avoid unnecessary full rewrites of old
                                                              // SST files (default 30 days from optimize_level_style_compaction).
    cf_opts.set_ttl(0);
    cf_opts
}

#[inline]
fn rocksdb_options() -> Options {
    let mut opts = Options::default();
    opts.create_missing_column_families(true);
    opts.create_if_missing(true);
    opts.set_use_fsync(false);
    opts.set_keep_log_file_num(1);
    opts.set_bytes_per_sync(1 << 20); // e.g., 1MB
    opts.set_write_buffer_size(1 << 28); // e.g., 256MB
    opts.set_max_bytes_for_level_base(1 << 28); // e.g., 256MB
    opts.set_max_total_wal_size(1 << 29); // e.g., 512MB
    opts.enable_statistics();
    opts.increase_parallelism(2);
    opts.set_use_direct_io_for_flush_and_compaction(true);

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

impl DataBase {
    pub fn open<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        _disable_auto_compactions: bool,
    ) -> Self {
        let total_cache_size = cache_size;
        let shared_cache = Cache::new_hyper_clock_cache(
            1024 * 1024 * total_cache_size,
            8192, // 8KB typical block size
        );
        info!(
            target = "rocksdb",
            "Created shared Clock Cache with size: {}MB", total_cache_size
        );

        let latest_block_hash_cf = ColumnFamilyDescriptor::new(
            StorageTypeColumn::LatestBlockHash.to_str(),
            rocksdb_column_options(&shared_cache),
        );
        let block_hash_to_block_info_cf = ColumnFamilyDescriptor::new(
            StorageTypeColumn::BlockHashToBlockInfo.to_str(),
            rocksdb_column_options(&shared_cache),
        );
        let block_num_to_block_hash_cf = ColumnFamilyDescriptor::new(
            StorageTypeColumn::BlockNumToBlockHash.to_str(),
            rocksdb_column_options(&shared_cache),
        );
        let address_to_account_cf = ColumnFamilyDescriptor::new(
            StorageTypeColumn::AddressToAccount.to_str(),
            rocksdb_column_options(&shared_cache),
        );
        let address_to_storage_cf = ColumnFamilyDescriptor::new(
            StorageTypeColumn::AddressToStorage.to_str(),
            rocksdb_column_options(&shared_cache),
        );
        let hash_to_code_cf = ColumnFamilyDescriptor::new(
            StorageTypeColumn::HashToCode.to_str(),
            rocksdb_column_options(&shared_cache),
        );
        let cfs = vec![
            latest_block_hash_cf,
            block_hash_to_block_info_cf,
            block_num_to_block_hash_cf,
            address_to_account_cf,
            address_to_storage_cf,
            hash_to_code_cf,
        ];
        let db_opt = rocksdb_options();
        let db = DB::open_cf_descriptors(&db_opt, path, cfs).unwrap();
        let cols = vec![
            (
                StorageTypeColumn::LatestBlockHash,
                NonNull::new(
                    db.cf_handle(StorageTypeColumn::LatestBlockHash.to_str())
                        .unwrap() as *const _ as *mut _,
                )
                .unwrap(),
            ),
            (
                StorageTypeColumn::BlockHashToBlockInfo,
                NonNull::new(
                    db.cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
                        .unwrap() as *const _ as *mut _,
                )
                .unwrap(),
            ),
            (
                StorageTypeColumn::BlockNumToBlockHash,
                NonNull::new(
                    db.cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
                        .unwrap() as *const _ as *mut _,
                )
                .unwrap(),
            ),
            (
                StorageTypeColumn::AddressToAccount,
                NonNull::new(
                    db.cf_handle(StorageTypeColumn::AddressToAccount.to_str())
                        .unwrap() as *const _ as *mut _,
                )
                .unwrap(),
            ),
            (
                StorageTypeColumn::AddressToStorage,
                NonNull::new(
                    db.cf_handle(StorageTypeColumn::AddressToStorage.to_str())
                        .unwrap() as *const _ as *mut _,
                )
                .unwrap(),
            ),
            (
                StorageTypeColumn::HashToCode,
                NonNull::new(
                    db.cf_handle(StorageTypeColumn::HashToCode.to_str())
                        .unwrap() as *const _ as *mut _,
                )
                .unwrap(),
            ),
        ];
        Self { db, _cols: cols }
    }
}

impl DataBase {
    /// Where this database lives. The bulk loader stages its SST files inside
    /// it so `ingest_external_file` can move them in instead of copying them
    /// across filesystems.
    pub fn path(&self) -> &Path {
        self.db.path()
    }

    /// Adds SST files built from an ascending key stream straight to `column`,
    /// skipping the WAL, the memtable and the compactions the same records
    /// would cost as batch writes. The files must hold no key the column family
    /// already has: RocksDB would accept them (the ingested copy wins by global
    /// seqno), but a migration writes each key once into a fresh database, so a
    /// duplicate means the caller got its key stream wrong.
    pub fn ingest_bulk(&self, column: BulkColumn, paths: Vec<PathBuf>) -> Result<(), Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let cf = self.db.cf_handle(column.column().to_str()).unwrap();
        self.db
            .ingest_external_file_cf_opts(cf, &ingest_external_file_options(), paths)?;
        Ok(())
    }

    /// Flush every column family's memtable to SST files. Test/bench
    /// helper so read measurements exercise the SST + block-cache path
    /// instead of the memtable; not used on any production path.
    pub fn flush_all(&self) {
        for column in [
            StorageTypeColumn::LatestBlockHash,
            StorageTypeColumn::BlockHashToBlockInfo,
            StorageTypeColumn::BlockNumToBlockHash,
            StorageTypeColumn::AddressToAccount,
            StorageTypeColumn::AddressToStorage,
            StorageTypeColumn::HashToCode,
        ] {
            let cf = self.db.cf_handle(column.to_str()).unwrap();
            self.db.flush_cf(cf).unwrap();
        }
    }
}

impl StateDBProvider for Arc<DataBase> {
    type StateDBReadWrite = Arc<DataBase>;

    fn db_at(&self, block_id: BlockId) -> Result<Option<Self::StateDBReadWrite>, Error> {
        match block_id {
            BlockId::Number(block_number_or_tag) => match block_number_or_tag {
                BlockNumberOrTag::Latest | BlockNumberOrTag::Pending => {
                    return Ok(Some(self.clone()));
                }
                _ => Ok(None),
            },
            BlockId::Hash(_) => Ok(None),
        }
    }
}

impl LatestStateDBIterator for DataBase {
    /// account address -> raw account
    fn account_iter(&self) -> impl Iterator<Item = Result<(H256, NewAccount), Error>> {
        let address_to_account_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToAccount.to_str())
            .unwrap();
        let iter = self.db.iterator_cf_opt(
            address_to_account_cf,
            rocksdb_read_options(),
            rocksdb::IteratorMode::Start,
        );
        iter.map(|item| {
            let (key, value) = item?;
            let address = H256::from_slice(key.as_ref());
            let mut raw_account_slice = value.as_ref();
            let account = SlimAccount::decode(&mut raw_account_slice)
                .expect(format!("Invalid account data for address {:?}", address).as_str());
            let account = NewAccount {
                address,
                balance: account.balance,
                nonce: account.nonce,
                code_hash: if account.code_hash.is_zero() {
                    KECCAK256_EMPTY.0.into()
                } else {
                    account.code_hash
                },
            };
            Ok((address, account))
        })
    }

    /// code hash -> code
    fn code_iter(&self) -> impl Iterator<Item = Result<(H256, Bytes), Error>> {
        let hash_to_code_cf = self
            .db
            .cf_handle(StorageTypeColumn::HashToCode.to_str())
            .unwrap();
        let iter = self.db.iterator_cf_opt(
            hash_to_code_cf,
            rocksdb_read_options(),
            rocksdb::IteratorMode::Start,
        );
        iter.map(|item| {
            let (key, value) = item?;
            let code_hash = H256::from_slice(key.as_ref());
            Ok((code_hash, Bytes::from(value)))
        })
    }

    /// account address | storage index -> storage value
    fn storage_iter(&self) -> impl Iterator<Item = Result<(H256, H256, U256), Error>> {
        let address_to_storage_cf = self
            .db
            .cf_handle(StorageTypeColumn::AddressToStorage.to_str())
            .unwrap();
        let iter = self.db.iterator_cf_opt(
            address_to_storage_cf,
            rocksdb_read_options(),
            rocksdb::IteratorMode::Start,
        );
        iter.map(|item| {
            let (key, value) = item?;
            let address_bytes = &key[..32];
            let address = H256::from_slice(address_bytes);
            let key_bytes = &key[32..64];
            let storage_key = H256::from_slice(key_bytes);
            let storage_value = U256::from_be_slice(value.as_ref());
            Ok((address, storage_key, storage_value))
        })
    }
}

impl BlockIterator for DataBase {
    fn block_info_iter(&self) -> impl Iterator<Item = Result<BlockInfo, Error>> {
        let block_hash_to_block_info_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockHashToBlockInfo.to_str())
            .unwrap();
        let iter = self.db.iterator_cf_opt(
            block_hash_to_block_info_cf,
            rocksdb_read_options(),
            rocksdb::IteratorMode::Start,
        );
        iter.map(|item| {
            let (_, value) = item?;
            let block_info: BlockInfo = from_slice(value.as_ref())?;
            Ok(block_info)
        })
    }

    fn block_hash_iter(&self) -> impl Iterator<Item = Result<(u64, H256), Error>> {
        let block_num_to_block_hash_cf = self
            .db
            .cf_handle(StorageTypeColumn::BlockNumToBlockHash.to_str())
            .unwrap();
        let iter = self.db.iterator_cf_opt(
            block_num_to_block_hash_cf,
            rocksdb_read_options(),
            rocksdb::IteratorMode::Start,
        );
        iter.map(|item| {
            let (key, value) = item?;
            let block_num: u64 = U256::from_be_slice(key.as_ref()).try_into().unwrap();
            let block_hash = H256::from_slice(value.as_ref());
            Ok((block_num, block_hash))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::StateDBWrapper;
    use crate::interface::EvmStorageWrite;
    use leafage_evm_types::{AccountStorageDiff, Block, BlockStorageDiff, Header, IndexValuePair};

    fn make_block_info(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
        let mut raw = leafage_evm_types::RawHeader::default();
        raw.number = number;
        raw.parent_hash = parent_hash;
        BlockInfo {
            inner: Block {
                header: Header {
                    hash,
                    inner: raw,
                    ..Default::default()
                },
                ..Default::default()
            },
            other: Default::default(),
        }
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

    /// Batched reads must agree with the scalar reads for present keys,
    /// missing keys (None / zero) and duplicated inputs, in input order.
    #[test]
    fn test_batched_reads_match_scalar_reads() {
        let dir = std::env::temp_dir().join(format!(
            "leafage-snapshot-multiget-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBase::open(&dir, 64, false));
            let state = StateDBWrapper(db.clone());

            let code_hash = H256::repeat_byte(0xcc);
            let code = Bytes::from(vec![0x60u8, 0x80, 0x60, 0x40]);
            let mut diff = BlockStorageDiff::default();
            for n in 1u8..=8 {
                diff.new_accounts.push(NewAccount {
                    address: H256::repeat_byte(n),
                    balance: U256::from(n as u64 * 100),
                    nonce: n as u64,
                    code_hash: if n % 2 == 0 {
                        code_hash
                    } else {
                        KECCAK256_EMPTY.0.into()
                    },
                });
                diff.storage_diffs.push(AccountStorageDiff {
                    address: H256::repeat_byte(n),
                    diffs: vec![IndexValuePair {
                        index: H256::repeat_byte(0x10 + n),
                        value: U256::from(n as u64 * 7),
                    }],
                });
            }
            diff.new_codes.push(leafage_evm_types::NewCode {
                code_hash,
                code: code.clone(),
            });
            let block = make_block_info(1, H256::repeat_byte(0x11), H256::ZERO);
            state.update_block(block, diff).unwrap();

            // Present, missing and duplicated keys, deliberately unsorted.
            let addresses: Vec<H256> = [3u8, 1, 8, 3, 0xee]
                .iter()
                .map(|n| H256::repeat_byte(*n))
                .collect();
            let batched = db.read_account_many(&addresses).unwrap();
            for (address, got) in addresses.iter().zip(&batched) {
                assert_eq!(got, &db.read_account(*address).unwrap());
            }
            assert!(batched[4].is_none());

            let storage_keys: Vec<(H256, H256)> = [5u8, 2, 5, 0xee]
                .iter()
                .map(|n| (H256::repeat_byte(*n), H256::repeat_byte(0x10 + n)))
                .collect();
            let batched = db.read_storage_many(&storage_keys).unwrap();
            for ((address, key), got) in storage_keys.iter().zip(&batched) {
                assert_eq!(got, &db.read_storage(*address, *key).unwrap());
            }
            assert_eq!(batched[3], U256::ZERO);

            let code_hashes = vec![code_hash, H256::repeat_byte(0xdd), code_hash];
            let batched = db.read_code_many(&code_hashes).unwrap();
            assert_eq!(batched[0], Some(code.clone()));
            assert_eq!(batched[1], None);
            assert_eq!(batched[2], Some(code));

            assert!(db.read_account_many(&[]).unwrap().is_empty());
            assert!(db.read_storage_many(&[]).unwrap().is_empty());
            assert!(db.read_code_many(&[]).unwrap().is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The `rewind` command relies on `update_block` with an empty diff being
    /// a pure head-pointer move: it must re-insert the target's BlockInfo and
    /// reset LatestBlockHash while leaving the flat state untouched, and a
    /// later replay of the skipped diffs must converge back to the old head.
    #[test]
    fn test_empty_diff_update_block_rewinds_head_pointer() {
        let dir = std::env::temp_dir().join(format!(
            "leafage-snapshot-rewind-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let db = Arc::new(DataBase::open(&dir, 64, false));
            let state = StateDBWrapper(db.clone());

            let addr = H256::repeat_byte(0xaa);
            let slot = H256::repeat_byte(0x01);

            let block1 = make_block_info(1, H256::repeat_byte(0x11), H256::ZERO);
            state
                .update_block(block1.clone(), make_diff(addr, slot, 100, 1, 7))
                .unwrap();
            let block2 = make_block_info(2, H256::repeat_byte(0x22), block1.header.hash);
            let diff2 = make_diff(addr, slot, 200, 2, 9);
            state.update_block(block2.clone(), diff2.clone()).unwrap();

            // Rewind the head pointer to block 1 with an empty diff.
            state
                .update_block(block1.clone(), BlockStorageDiff::default())
                .unwrap();
            let head = state.last_committed_block().unwrap().unwrap();
            assert_eq!(head.header.number, 1);
            assert_eq!(head.header.hash, block1.header.hash);

            // Flat state is untouched: still the block-2 values.
            let account = db.read_account(addr).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(200));
            assert_eq!(account.nonce, 2);
            assert_eq!(db.read_storage(addr, slot).unwrap(), U256::from(9));

            // Replaying block 2's diff converges back to the old head.
            state.update_block(block2.clone(), diff2).unwrap();
            let head = state.last_committed_block().unwrap().unwrap();
            assert_eq!(head.header.number, 2);
            assert_eq!(head.header.hash, block2.header.hash);
            let account = db.read_account(addr).unwrap().unwrap();
            assert_eq!(account.balance, U256::from(200));
            assert_eq!(db.read_storage(addr, slot).unwrap(), U256::from(9));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
