//! Tempo state reads for T14 account commitments.
//!
//! Execution keeps commitments as journaled storage (see
//! [`leafage_evm_chains::tempo::commitment`]). [`TempoStorage`] wraps an
//! [`EvmStorageRead`] so a storage miss for one of those slots reads the row the
//! writer projected for the account at the selected block. A missing row reads as
//! zero, as for any storage slot. Other reads pass through unchanged.
use leafage_evm_chains::tempo::commitment;
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead, StateDB};
use leafage_evm_types::{
    AccountInfo, BlockId, BlockInfo, BlockStorageDiff, Bytecode, Bytes, H256, U256,
};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(crate) struct TempoStorage<T>(pub T);

impl<T: EvmStorageRead> EvmStorageRead for TempoStorage<T> {
    type Error = T::Error;
    type StateDB = TempoStateDB<T::StateDB>;

    fn state_at(&self, block_arg: BlockId) -> Result<Option<Self::StateDB>, Self::Error> {
        Ok(self.0.state_at(block_arg)?.map(TempoStateDB))
    }
}

impl<T: BlockIndex> BlockIndex for TempoStorage<T> {
    type Error = T::Error;

    fn get_block_by_id(&self, block_id: BlockId) -> Result<Option<BlockInfo>, Self::Error> {
        self.0.get_block_by_id(block_id)
    }

    fn get_block_by_id_arc(
        &self,
        block_id: BlockId,
    ) -> Result<Option<Arc<BlockInfo>>, Self::Error> {
        self.0.get_block_by_id_arc(block_id)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TempoStateDB<S>(S);

impl<S: StateDB> StateDB for TempoStateDB<S> {
    type Error = S::Error;

    fn basic(&self, address: H256) -> Result<Option<AccountInfo>, Self::Error> {
        self.0.basic(address)
    }

    fn code_by_hash(&self, code_hash: H256) -> Result<Bytecode, Self::Error> {
        self.0.code_by_hash(code_hash)
    }

    fn storage(&self, address: H256, index: H256) -> Result<U256, Self::Error> {
        match commitment::projected_key(address) {
            Some(key) => self.0.storage(commitment::NAMESPACE, key),
            None => self.0.storage(address, index),
        }
    }

    fn block_hash(&self, number: u64) -> Result<H256, Self::Error> {
        self.0.block_hash(number)
    }

    fn basic_many(&self, addresses: &[H256]) -> Result<Vec<Option<AccountInfo>>, Self::Error> {
        self.0.basic_many(addresses)
    }

    fn code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytecode>, Self::Error> {
        self.0.code_by_hash_many(code_hashes)
    }

    fn raw_code_by_hash(&self, code_hash: H256) -> Result<Bytes, Self::Error> {
        self.0.raw_code_by_hash(code_hash)
    }

    fn raw_code_by_hash_many(&self, code_hashes: &[H256]) -> Result<Vec<Bytes>, Self::Error> {
        self.0.raw_code_by_hash_many(code_hashes)
    }

    fn storage_many(&self, keys: &[(H256, H256)]) -> Result<Vec<U256>, Self::Error> {
        self.0.storage_many(keys)
    }

    fn supports_batched_reads(&self) -> bool {
        self.0.supports_batched_reads()
    }

    fn storage_slots(&self, address: H256) -> Result<Option<Vec<(H256, U256)>>, Self::Error> {
        self.0.storage_slots(address)
    }
}

impl<S: BlockContext> BlockContext for TempoStateDB<S> {
    type Error = <S as BlockContext>::Error;

    fn block_info(&self) -> Result<BlockInfo, Self::Error> {
        self.0.block_info()
    }

    fn block_info_arc(&self) -> Result<Arc<BlockInfo>, Self::Error> {
        self.0.block_info_arc()
    }

    fn state_diff(&self) -> Result<BlockStorageDiff, Self::Error> {
        self.0.state_diff()
    }

    fn state_diff_arc(&self) -> Result<Arc<BlockStorageDiff>, Self::Error> {
        self.0.state_diff_arc()
    }
}
