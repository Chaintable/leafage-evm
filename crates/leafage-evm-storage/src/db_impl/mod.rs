//! Database implementation for EVM storage.

mod archive_encoding;
mod rewind;
mod rocksdb_impl;

mod mdbx_impl;

mod error;

pub use archive_encoding::{
    encode_account_key, encode_block_num, encode_slim_account, encode_storage_key,
    inverted_block_encoding, set_inverted_block_encoding, ACCOUNT_KEY_LEN, STORAGE_KEY_LEN,
};
pub use error::Error as StorageError;
pub use mdbx_impl::{
    MDBXArchiveOptions, MDBXArchiveStateDB, MDBXArchiveStorage, MDBXArchiveWriteBatch, MDBXStateDB,
    MDBXStorage, MDBXSyncMode, MDBXWriteBatch,
};
pub use rocksdb;
#[cfg(test)]
pub(crate) use rocksdb_impl::ARCHIVE_DB_TEST_LOCK;
pub use rocksdb_impl::{
    init_archive_schema, is_archive_schema_v4, replay_get_trace, verify_udt_against_v2,
    verify_v4_against_source, ArchiveRocksDBStorage, ArchiveSchema, ArchiveStateDB, BulkColumn,
    RocksDBStorage, UdtConvertReport, UdtVerifyReport, V4ConvertReport, V4ReplayReport,
    V4VerifyReport,
};
pub(crate) use rocksdb_impl::{
    state_account_value, state_block_num_key, state_sst_writer_options, state_storage_key, SstSink,
};

use crate::db::{BlockIterator, LatestStateDBIterator, StateDBProvider, StateDBRead, StateDBWrite};
use leafage_evm_types::{BlockId, BlockInfo, Bytes, NewAccount, H256, U256};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum MultiStorage {
    RocksDBState(Arc<RocksDBStorage>),
    RocksDBArchive(Arc<ArchiveRocksDBStorage>),
    MDBXState(Arc<MDBXStorage>),
    MDBXArchive(Arc<MDBXArchiveStorage>),
}

#[derive(Debug, Clone, Copy)]
pub enum StorageKind {
    Rocksdb,
    MDBX,
}

impl FromStr for StorageKind {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "rocksdb" => Ok(StorageKind::Rocksdb),
            "mdbx" => Ok(StorageKind::MDBX),
            _ => Err(StorageError::UnSupported(format!(
                "unsupported storage kind: {}",
                s
            ))),
        }
    }
}

impl MultiStorage {
    /// Open Apertum's archive with its chain-scoped extended-header fallback.
    pub fn open_apertum_archive<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        disable_auto_compactions: bool,
        archive_zstd_compression: bool,
    ) -> Result<Self, StorageError> {
        let db = ArchiveRocksDBStorage::open_with_apertum_header_compatibility(
            path,
            cache_size,
            disable_auto_compactions,
            archive_zstd_compression,
        );
        Ok(MultiStorage::RocksDBArchive(Arc::new(db)))
    }

    pub fn open<P: AsRef<Path>>(
        path: P,
        cache_size: usize,
        kind: StorageKind,
        is_archive: bool,
        disable_auto_compactions: bool,
        archive_zstd_compression: bool,
    ) -> Result<Self, StorageError> {
        match (kind, is_archive) {
            (StorageKind::Rocksdb, false) => {
                let db = RocksDBStorage::open(path, cache_size, disable_auto_compactions);
                Ok(MultiStorage::RocksDBState(Arc::new(db)))
            }
            (StorageKind::Rocksdb, true) => {
                let db = ArchiveRocksDBStorage::open(
                    path,
                    cache_size,
                    disable_auto_compactions,
                    archive_zstd_compression,
                );
                Ok(MultiStorage::RocksDBArchive(Arc::new(db)))
            }
            (StorageKind::MDBX, false) => {
                let db = MDBXStorage::open(path);
                Ok(MultiStorage::MDBXState(Arc::new(db)))
            }
            (StorageKind::MDBX, true) => {
                let db = MDBXArchiveStorage::open(path);
                Ok(MultiStorage::MDBXArchive(Arc::new(db)))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum MultiStateDB {
    RocksDBState(Arc<RocksDBStorage>),
    RocksDBArchive(ArchiveStateDB),
    MDBXState(MDBXStateDB),
    MDBXArchive(MDBXArchiveStateDB),
}

impl LatestStateDBIterator for MultiStorage {
    fn account_iter(&self) -> impl Iterator<Item = Result<(H256, NewAccount), StorageError>> {
        match self {
            MultiStorage::RocksDBState(db) => {
                Box::new(db.account_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::RocksDBArchive(db) => {
                Box::new(db.account_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXState(db) => {
                Box::new(db.account_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXArchive(db) => {
                Box::new(db.account_iter()) as Box<dyn Iterator<Item = _>>
            }
        }
    }

    fn code_iter(&self) -> impl Iterator<Item = Result<(H256, Bytes), StorageError>> {
        match self {
            MultiStorage::RocksDBState(db) => {
                Box::new(db.code_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::RocksDBArchive(db) => {
                Box::new(db.code_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXState(db) => Box::new(db.code_iter()) as Box<dyn Iterator<Item = _>>,
            MultiStorage::MDBXArchive(db) => {
                Box::new(db.code_iter()) as Box<dyn Iterator<Item = _>>
            }
        }
    }

    fn storage_iter(&self) -> impl Iterator<Item = Result<(H256, H256, U256), StorageError>> {
        match self {
            MultiStorage::RocksDBState(db) => {
                Box::new(db.storage_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::RocksDBArchive(db) => {
                Box::new(db.storage_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXState(db) => {
                Box::new(db.storage_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXArchive(db) => {
                Box::new(db.storage_iter()) as Box<dyn Iterator<Item = _>>
            }
        }
    }
}

impl BlockIterator for MultiStorage {
    fn block_info_iter(&self) -> impl Iterator<Item = Result<BlockInfo, StorageError>> {
        match self {
            MultiStorage::RocksDBState(db) => {
                Box::new(db.block_info_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::RocksDBArchive(db) => {
                Box::new(db.block_info_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXState(db) => {
                Box::new(db.block_info_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXArchive(db) => {
                Box::new(db.block_info_iter()) as Box<dyn Iterator<Item = _>>
            }
        }
    }

    fn block_hash_iter(&self) -> impl Iterator<Item = Result<(u64, H256), StorageError>> {
        match self {
            MultiStorage::RocksDBState(db) => {
                Box::new(db.block_hash_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::RocksDBArchive(db) => {
                Box::new(db.block_hash_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXState(db) => {
                Box::new(db.block_hash_iter()) as Box<dyn Iterator<Item = _>>
            }
            MultiStorage::MDBXArchive(db) => {
                Box::new(db.block_hash_iter()) as Box<dyn Iterator<Item = _>>
            }
        }
    }
}

impl StateDBProvider for MultiStorage {
    type StateDBReadWrite = MultiStateDB;

    fn db_at(&self, block_arg: BlockId) -> Result<Option<Self::StateDBReadWrite>, StorageError> {
        match self {
            MultiStorage::RocksDBState(db) => db
                .db_at(block_arg)
                .map(|opt| opt.map(MultiStateDB::RocksDBState)),
            MultiStorage::RocksDBArchive(db) => db
                .db_at(block_arg)
                .map(|opt| opt.map(MultiStateDB::RocksDBArchive)),
            MultiStorage::MDBXState(db) => db
                .db_at(block_arg)
                .map(|opt| opt.map(MultiStateDB::MDBXState)),
            MultiStorage::MDBXArchive(db) => db
                .db_at(block_arg)
                .map(|opt| opt.map(MultiStateDB::MDBXArchive)),
        }
    }

    fn on_shutdown(&self) {
        if let MultiStorage::RocksDBArchive(db) = self {
            ArchiveRocksDBStorage::on_shutdown(db);
        }
    }
}

impl StateDBRead for MultiStateDB {
    fn read_account(&self, address: H256) -> Result<Option<NewAccount>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_account(address),
            MultiStateDB::RocksDBArchive(db) => db.read_account(address),
            MultiStateDB::MDBXState(db) => db.read_account(address),
            MultiStateDB::MDBXArchive(db) => db.read_account(address),
        }
    }

    fn read_code(&self, code_hash: H256) -> Result<Option<Bytes>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_code(code_hash),
            MultiStateDB::RocksDBArchive(db) => db.read_code(code_hash),
            MultiStateDB::MDBXState(db) => db.read_code(code_hash),
            MultiStateDB::MDBXArchive(db) => db.read_code(code_hash),
        }
    }

    fn read_storage(&self, address: H256, key: H256) -> Result<U256, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_storage(address, key),
            MultiStateDB::RocksDBArchive(db) => db.read_storage(address, key),
            MultiStateDB::MDBXState(db) => db.read_storage(address, key),
            MultiStateDB::MDBXArchive(db) => db.read_storage(address, key),
        }
    }

    fn read_latest_block_hash(&self) -> Result<H256, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_latest_block_hash(),
            MultiStateDB::RocksDBArchive(db) => db.read_latest_block_hash(),
            MultiStateDB::MDBXState(db) => db.read_latest_block_hash(),
            MultiStateDB::MDBXArchive(db) => db.read_latest_block_hash(),
        }
    }

    fn read_block_info(&self, block_hash: H256) -> Result<Option<BlockInfo>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_block_info(block_hash),
            MultiStateDB::RocksDBArchive(db) => db.read_block_info(block_hash),
            MultiStateDB::MDBXState(db) => db.read_block_info(block_hash),
            MultiStateDB::MDBXArchive(db) => db.read_block_info(block_hash),
        }
    }

    fn read_block_info_arc(
        &self,
        block_hash: H256,
    ) -> Result<Option<Arc<BlockInfo>>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_block_info_arc(block_hash),
            MultiStateDB::RocksDBArchive(db) => db.read_block_info_arc(block_hash),
            MultiStateDB::MDBXState(db) => db.read_block_info_arc(block_hash),
            MultiStateDB::MDBXArchive(db) => db.read_block_info_arc(block_hash),
        }
    }

    fn read_block_hash(&self, block_num: u64) -> Result<H256, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_block_hash(block_num),
            MultiStateDB::RocksDBArchive(db) => db.read_block_hash(block_num),
            MultiStateDB::MDBXState(db) => db.read_block_hash(block_num),
            MultiStateDB::MDBXArchive(db) => db.read_block_hash(block_num),
        }
    }

    // The batched reads must dispatch explicitly: falling back to the
    // trait defaults here would loop scalar reads on the enum and never
    // reach the MultiGet override of the non-archive RocksDB backend.
    fn read_account_many(
        &self,
        addresses: &[H256],
    ) -> Result<Vec<Option<NewAccount>>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_account_many(addresses),
            MultiStateDB::RocksDBArchive(db) => db.read_account_many(addresses),
            MultiStateDB::MDBXState(db) => db.read_account_many(addresses),
            MultiStateDB::MDBXArchive(db) => db.read_account_many(addresses),
        }
    }

    fn read_code_many(&self, code_hashes: &[H256]) -> Result<Vec<Option<Bytes>>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_code_many(code_hashes),
            MultiStateDB::RocksDBArchive(db) => db.read_code_many(code_hashes),
            MultiStateDB::MDBXState(db) => db.read_code_many(code_hashes),
            MultiStateDB::MDBXArchive(db) => db.read_code_many(code_hashes),
        }
    }

    fn read_storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_storage_many(keys),
            MultiStateDB::RocksDBArchive(db) => db.read_storage_many(keys),
            MultiStateDB::MDBXState(db) => db.read_storage_many(keys),
            MultiStateDB::MDBXArchive(db) => db.read_storage_many(keys),
        }
    }

    fn supports_batched_reads(&self) -> bool {
        match self {
            MultiStateDB::RocksDBState(db) => db.supports_batched_reads(),
            MultiStateDB::RocksDBArchive(db) => db.supports_batched_reads(),
            MultiStateDB::MDBXState(db) => db.supports_batched_reads(),
            MultiStateDB::MDBXArchive(db) => db.supports_batched_reads(),
        }
    }

    fn read_storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => db.read_storage_slots(address),
            MultiStateDB::RocksDBArchive(db) => db.read_storage_slots(address),
            MultiStateDB::MDBXState(db) => db.read_storage_slots(address),
            MultiStateDB::MDBXArchive(db) => db.read_storage_slots(address),
        }
    }
}

pub enum MultiWriteBatch {
    RocksDBStateBatch(rocksdb::WriteBatch),
    RocksDBArchiveBatch(<ArchiveStateDB as StateDBWrite>::DBWriteBatch),
    MDBXBatch(MDBXWriteBatch),
    MDBXArchiveBatch(MDBXArchiveWriteBatch),
}

impl StateDBWrite for MultiStateDB {
    type DBWriteBatch = MultiWriteBatch;

    fn prepare_write_batch(&self) -> Result<Self::DBWriteBatch, StorageError> {
        match self {
            MultiStateDB::RocksDBState(db) => Ok(MultiWriteBatch::RocksDBStateBatch(
                db.prepare_write_batch()?,
            )),
            MultiStateDB::RocksDBArchive(db) => Ok(MultiWriteBatch::RocksDBArchiveBatch(
                db.prepare_write_batch()?,
            )),
            MultiStateDB::MDBXState(db) => {
                Ok(MultiWriteBatch::MDBXBatch(db.prepare_write_batch()?))
            }
            MultiStateDB::MDBXArchive(db) => {
                Ok(MultiWriteBatch::MDBXArchiveBatch(db.prepare_write_batch()?))
            }
        }
    }

    fn write_latest_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_hash: H256,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.write_latest_block_hash(b, block_hash)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.write_latest_block_hash(b, block_hash)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.write_latest_block_hash(b, block_hash)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.write_latest_block_hash(b, block_hash)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn write_block_info(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_info: BlockInfo,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.write_block_info(b, block_info)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.write_block_info(b, block_info)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.write_block_info(b, block_info)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.write_block_info(b, block_info)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn write_block_hash(
        &self,
        batch: &mut Self::DBWriteBatch,
        block_num: u64,
        block_hash: H256,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.write_block_hash(b, block_num, block_hash)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.write_block_hash(b, block_num, block_hash)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.write_block_hash(b, block_num, block_hash)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.write_block_hash(b, block_num, block_hash)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn write_account(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        block_num: u64,
        raw_account: Option<NewAccount>,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.write_account(b, address, block_num, raw_account)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.write_account(b, address, block_num, raw_account)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.write_account(b, address, block_num, raw_account)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.write_account(b, address, block_num, raw_account)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn write_code(
        &self,
        batch: &mut Self::DBWriteBatch,
        code_hash: H256,
        code: Bytes,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.write_code(b, code_hash, code)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.write_code(b, code_hash, code)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.write_code(b, code_hash, code)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.write_code(b, code_hash, code)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn write_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        key: H256,
        block_num: u64,
        value: U256,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.write_storage(b, address, key, block_num, value)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.write_storage(b, address, key, block_num, value)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.write_storage(b, address, key, block_num, value)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.write_storage(b, address, key, block_num, value)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn clear_storage(
        &self,
        batch: &mut Self::DBWriteBatch,
        address: H256,
        block_num: u64,
    ) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => {
                db.clear_storage(b, address, block_num)
            }
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.clear_storage(b, address, block_num)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => {
                db.clear_storage(b, address, block_num)
            }
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => {
                db.clear_storage(b, address, block_num)
            }
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }

    fn commit(&self, batch: Self::DBWriteBatch) -> Result<(), StorageError> {
        match (self, batch) {
            (MultiStateDB::RocksDBState(db), MultiWriteBatch::RocksDBStateBatch(b)) => db.commit(b),
            (MultiStateDB::RocksDBArchive(db), MultiWriteBatch::RocksDBArchiveBatch(b)) => {
                db.commit(b)
            }
            (MultiStateDB::MDBXState(db), MultiWriteBatch::MDBXBatch(b)) => db.commit(b),
            (MultiStateDB::MDBXArchive(db), MultiWriteBatch::MDBXArchiveBatch(b)) => db.commit(b),
            _ => Err(StorageError::UnSupported("Batch type mismatch".to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::StateDBWrapper;
    use crate::interface::{EvmStorageWrapper, StateDB};
    use leafage_evm_types::BlockNumberOrTag;

    /// The capability flag must survive every wrapper of the real
    /// non-archive RocksDB stack: a missed forwarding anywhere defaults
    /// to `false` and silently disables batch-capability consumers
    /// (multicall prefetch) with no functional failure to catch it.
    #[test]
    fn batched_read_capability_propagates_through_the_stack() {
        let dir = std::env::temp_dir().join(format!(
            "leafage-cap-probe-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db =
                MultiStorage::open(&dir, 64, StorageKind::Rocksdb, false, false, false).unwrap();
            let state = db
                .db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            assert!(StateDBRead::supports_batched_reads(&state));
            let wrapped = StateDBWrapper(state);
            assert!(StateDB::<crate::RevmState>::supports_batched_reads(
                &wrapped
            ));
            assert!(EvmStorageWrapper {
                db: &wrapped,
                ovm_address: None,
                normalize_state_key: false,
                zksync: false,
            }
            .supports_batched_reads());
            // The OVM balance override forces the scalar account path,
            // so the wrapper reports false there.
            assert!(!EvmStorageWrapper {
                db: &wrapped,
                ovm_address: Some(H256::repeat_byte(1)),
                normalize_state_key: false,
                zksync: false,
            }
            .supports_batched_reads());
            // ZKsync Era system contracts also force the scalar account path.
            assert!(!EvmStorageWrapper {
                db: &wrapped,
                ovm_address: None,
                normalize_state_key: false,
                zksync: true,
            }
            .supports_batched_reads());
        }
        let _ = std::fs::remove_dir_all(&dir);

        // Archive Schema v4 enables batched reads while Archive Schema v3 keeps
        // eager multicall prefetch disabled.
        let _archive_lock = ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (schema, expected) in [
            (crate::ArchiveSchema::V3, false),
            (crate::ArchiveSchema::V4, true),
        ] {
            let arch_dir = std::env::temp_dir().join(format!(
                "leafage-cap-arch-{:?}-{}-{:?}",
                schema,
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&arch_dir);
            std::fs::create_dir_all(&arch_dir).unwrap();
            crate::init_archive_schema(&arch_dir, schema).unwrap();
            crate::set_inverted_block_encoding(true);
            {
                let db = MultiStorage::open(&arch_dir, 32, StorageKind::Rocksdb, true, true, false)
                    .unwrap();
                let state = db
                    .db_at(BlockId::Number(BlockNumberOrTag::Latest))
                    .unwrap()
                    .unwrap();
                assert_eq!(StateDBRead::supports_batched_reads(&state), expected);
                let wrapped = StateDBWrapper(state);
                assert_eq!(
                    StateDB::<crate::RevmState>::supports_batched_reads(&wrapped),
                    expected
                );
            }
            let _ = std::fs::remove_dir_all(&arch_dir);
        }
    }
}
