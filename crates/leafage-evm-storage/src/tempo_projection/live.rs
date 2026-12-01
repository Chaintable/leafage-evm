//! A Tempo service validates and publishes its projection with the same commit
//! as the block's native state. Ordinary chains use StateTree directly.
use super::{
    activation, check_public_address, clear_coverage, Baseline, ProjectionSlots, ProjectionState,
    COLLISION, NAMESPACE,
};
use crate::{
    BlockContext, BlockIndex, DiffLayer, Error, EvmStorageRead, EvmStorageWrite, HybridStateDB,
    StateDB, StateDBProvider, StateDBRead, StateDBWrapper, StateTree, StorageError,
};
use alloy::primitives::{keccak256, Address, B256};
use anyhow::{ensure, Context};
use leafage_evm_types::{
    AccountInfo, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, Bytecode, U256,
};
use std::{fmt::Debug, sync::Arc};

type StateError = Error<StorageError>;

fn invalid(reason: impl ToString) -> StateError {
    StorageError::UnSupported(reason.to_string()).into()
}

/// The tree may flush a competing branch before it publishes its new index.
/// A height check alone would join an old overlay to that sibling's disk state.
fn descends_from<'a>(
    block: &BlockInfo,
    mut layers: impl Iterator<Item = &'a DiffLayer>,
    disk: &BlockInfo,
) -> bool {
    if block.header.number <= disk.header.number {
        return block.header.number == disk.header.number && block.header.hash == disk.header.hash;
    }
    layers.any(|layer| {
        layer.block_info.header.number.checked_sub(1) == Some(disk.header.number)
            && layer.block_info.header.parent_hash == disk.header.hash
    })
}

pub struct TempoStorage<D> {
    tree: Arc<StateTree<D>>,
    baseline: Option<Arc<Baseline>>,
}

impl<D: StateDBProvider> TempoStorage<D>
where
    D::StateDBReadWrite: ProjectionSlots,
{
    /// Bind the projection to the same tree used by the service. Certified
    /// updates must pass through this wrapper and its under-lock validation.
    pub fn attach(
        tree: Arc<StateTree<D>>,
        baseline: Option<Arc<Baseline>>,
    ) -> Result<Self, StateError> {
        if let Some(baseline) = &baseline {
            let state = tree.durable_state()?;
            let block = state.block_info_arc()?;
            if block.header.number == baseline.anchor.block_number {
                baseline.check_seed(&state.0, &block).map_err(invalid)?;
            } else if block.header.number > baseline.anchor.block_number
                && !baseline.anchor.covers(&block)
            {
                return Err(invalid(
                    "Tempo projection head lacks continuous coverage from the configured baseline",
                ));
            }
        }
        Ok(Self { tree, baseline })
    }
}

impl<D: StateDBProvider> TempoStorage<D> {
    /// The by-hash archive handle can also carry an old sibling's header.
    /// Resolve its height against the canonical overlay or the durable index.
    fn canonical_hash(&self, height: u64) -> Result<Option<B256>, StateError> {
        if let Some(hash) = self.tree.overlay_hash(height) {
            return Ok(Some(hash));
        }
        let state = self.tree.durable_state()?;
        let head = state.block_info_arc()?;
        Ok(if height == head.header.number {
            Some(head.header.hash)
        } else if height < head.header.number {
            Some(state.block_hash(height)?)
        } else {
            None
        })
    }

    fn pinned_id(&self, id: BlockId) -> Result<Option<BlockId>, StateError> {
        if self.baseline.is_none() {
            return Ok(Some(id));
        }
        match id {
            BlockId::Number(BlockNumberOrTag::Number(height)) => Ok(self
                .canonical_hash(height)?
                .map(|hash| BlockId::Hash(hash.into()))),
            BlockId::Number(BlockNumberOrTag::Latest | BlockNumberOrTag::Pending) => Ok(self
                .tree
                .get_block_by_id_arc(id)?
                .map(|head| BlockId::Hash(head.header.hash.into()))),
            _ => Ok(Some(id)),
        }
    }
}

impl<D: StateDBProvider> EvmStorageWrite for TempoStorage<D>
where
    D::StateDBReadWrite: ProjectionSlots,
{
    type Error = StateError;

    fn update_block(&self, mut block: BlockInfo, diff: BlockStorageDiff) -> Result<(), StateError> {
        clear_coverage(&mut block);
        let Some(baseline) = &self.baseline else {
            return self.tree.update_block(block, diff);
        };
        self.tree
            .update_block_checked(block, diff, |parent_view, disk, block, diff| {
                let head = disk.block_info_arc()?;
                let parent = parent_view.head().unwrap_diff_layer();
                if block.header.number <= head.header.number
                    || !descends_from(&parent.block_info, parent_view.diff_layers(), &head)
                {
                    return Err(invalid(
                        "Tempo reorg crosses the durable projection head; rewind required",
                    ));
                }
                if parent.block_info.header.number.checked_add(1) != Some(block.header.number) {
                    return Err(invalid("disconnected Tempo projection block"));
                }
                if diff.parent_hash != parent.block_info.header.state_root {
                    return Err(invalid(
                        "Tempo projection diff does not match the parent state root",
                    ));
                }
                baseline.validate_diff(block, diff).map_err(invalid)?;
                if block.header.number == baseline.anchor.block_number {
                    if !baseline.is_pre_fork() {
                        return Err(invalid("start at the complete Tempo commitment snapshot"));
                    }
                    // All earlier transitions rejected writes to the namespace.
                    // The durable prefix is therefore also the parent's complete prefix.
                    baseline.check_seed(&disk.0, block).map_err(invalid)?;
                    baseline.anchor.stamp(block).map_err(invalid)?;
                } else if block.header.number > baseline.anchor.block_number {
                    baseline
                        .advance(&parent.block_info, block)
                        .map_err(invalid)?;
                }
                Ok(parent_view.head_above_checkpoint(head.header.hash))
            })
    }

    fn has_block(&self, hash: B256) -> bool {
        self.tree.has_block(hash)
    }
    fn last_committed_block(&self) -> Result<Option<BlockInfo>, StateError> {
        self.tree.last_committed_block()
    }
}

impl<D: StateDBProvider> BlockIndex for TempoStorage<D> {
    type Error = StateError;

    fn get_block_by_id_arc(&self, id: BlockId) -> Result<Option<Arc<BlockInfo>>, StateError> {
        match self.pinned_id(id)? {
            Some(id) => self.tree.get_block_by_id_arc(id),
            None => Ok(None),
        }
    }
}

impl<D: StateDBProvider + Debug> EvmStorageRead for TempoStorage<D> {
    type Error = StateError;
    type StateDB = TempoState<D::StateDBReadWrite>;

    fn state_at(&self, id: BlockId) -> Result<Option<Self::StateDB>, StateError> {
        let Some(id) = self.pinned_id(id)? else {
            return Ok(None);
        };
        let Some(inner) = self.tree.state_at(id)? else {
            return Ok(None);
        };
        let block = inner.block_info_arc()?;
        let mut coverage = None;
        if let Some(baseline) = &self.baseline {
            if (baseline.anchor.covers(&block) || baseline.anchor.matches(&block))
                && self.canonical_hash(block.header.number)? == Some(block.header.hash)
            {
                let base = inner.statedb.block_info_arc()?;
                if descends_from(&block, inner.flattened.diff_layers(), &base) {
                    coverage = Some((baseline.anchor.chain_id, base.header.hash));
                }
            }
        }
        Ok(Some(TempoState {
            inner,
            block,
            coverage,
        }))
    }
}

/// The raw reserved namespace is never exposed through native StateDB reads.
/// The private reader uses the same immutable overlay and captured disk checkpoint.
#[derive(Clone, Debug)]
pub struct TempoState<D> {
    inner: HybridStateDB<StateDBWrapper<D>>,
    block: Arc<BlockInfo>,
    coverage: Option<(u64, B256)>,
}

impl<D: StateDBRead> ProjectionState for TempoState<D> {
    fn config_commitment(&self, chain_id: u64, account: Address) -> anyhow::Result<B256> {
        let fork = activation(chain_id).context("unsupported Tempo chain ID")?;
        if self.block.header.timestamp < fork {
            return Ok(B256::ZERO);
        }
        check_public_address(chain_id, account)?;
        let unavailable = || {
            anyhow::anyhow!(
                "TEMPO_PROJECTION_DATA_UNAVAILABLE: block {} {}",
                self.block.header.number,
                self.block.header.hash
            )
        };
        let (_, head) = self
            .coverage
            .filter(|(chain, _)| *chain == chain_id)
            .ok_or_else(unavailable)?;
        let slot = keccak256(account);
        if let Some(value) = self
            .inner
            .flattened
            .diff_layers()
            .find_map(|layer| layer.storage.get(&(NAMESPACE, slot)))
        {
            return Ok(B256::from(value.to_be_bytes::<32>()));
        }
        let disk = &self.inner.statedb.0;
        ensure!(disk.read_latest_block_hash()? == head, unavailable());
        let value = disk.read_storage(NAMESPACE, slot)?;
        ensure!(disk.read_latest_block_hash()? == head, unavailable());
        Ok(B256::from(value.to_be_bytes::<32>()))
    }
}

fn check_key(key: B256) -> Result<(), StateError> {
    if key == NAMESPACE {
        return Err(invalid(COLLISION));
    }
    Ok(())
}

impl<D: StateDBRead> StateDB for TempoState<D> {
    type Error = StateError;

    fn basic(&self, key: B256) -> Result<Option<AccountInfo>, StateError> {
        check_key(key)?;
        self.inner.basic(key)
    }
    fn storage(&self, key: B256, slot: B256) -> Result<U256, StateError> {
        check_key(key)?;
        self.inner.storage(key, slot)
    }
    fn storage_slots(&self, key: B256) -> Result<Option<Vec<(B256, U256)>>, StateError> {
        check_key(key)?;
        self.inner.storage_slots(key)
    }
    fn basic_many(&self, keys: &[B256]) -> Result<Vec<Option<AccountInfo>>, StateError> {
        for key in keys {
            check_key(*key)?;
        }
        self.inner.basic_many(keys)
    }
    fn storage_many(&self, keys: &[(B256, B256)]) -> Result<Vec<U256>, StateError> {
        for (key, _) in keys {
            check_key(*key)?;
        }
        self.inner.storage_many(keys)
    }
    fn supports_batched_reads(&self) -> bool {
        self.inner.supports_batched_reads()
    }
    fn code_by_hash(&self, hash: B256) -> Result<Bytecode, StateError> {
        self.inner.code_by_hash(hash)
    }
    fn code_by_hash_many(&self, hashes: &[B256]) -> Result<Vec<Bytecode>, StateError> {
        self.inner.code_by_hash_many(hashes)
    }
    fn block_hash(&self, height: u64) -> Result<B256, StateError> {
        self.inner.block_hash(height)
    }
}

impl<D: StateDBRead> BlockContext for TempoState<D> {
    type Error = StateError;
    fn block_info_arc(&self) -> Result<Arc<BlockInfo>, StateError> {
        Ok(self.block.clone())
    }
    fn state_diff_arc(&self) -> Result<Arc<BlockStorageDiff>, StateError> {
        self.inner.state_diff_arc()
    }
}
