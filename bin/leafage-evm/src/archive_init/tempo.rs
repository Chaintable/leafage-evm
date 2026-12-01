use super::ArchiveStorage;
use anyhow::{ensure, Context, Result};
use leafage_evm_storage::tempo_projection::{self, Baseline, ProjectionSlots};
use leafage_evm_storage::{StateDBProvider, StateDBRead};
use leafage_evm_types::{BlockId, BlockInfo, BlockStorageDiff, H256, U256};

pub(super) fn is_tempo(chain_id: &str) -> bool {
    chain_id
        .parse()
        .ok()
        .and_then(tempo_projection::activation)
        .is_some()
}

/// The feed can carry ordinary headers without being authorized to extend coverage.
#[derive(Clone, Copy)]
pub(super) enum Feed {
    Other,
    Unverified,
    Verified(u64),
}

impl Feed {
    pub(super) fn new(chain_id: &str, cursor: Option<&ProjectionCursor>) -> Self {
        if let Some(cursor) = cursor {
            Self::Verified(cursor.baseline.anchor.chain_id)
        } else if is_tempo(chain_id) {
            Self::Unverified
        } else {
            Self::Other
        }
    }

    pub(super) fn prepare(self, block: &mut BlockInfo, diff: &BlockStorageDiff) -> Result<()> {
        match self {
            Self::Other => return Ok(()),
            Self::Verified(chain) => tempo_projection::validate_diff(chain, block, diff)?,
            Self::Unverified => {}
        }
        tempo_projection::clear_coverage(block);
        Ok(())
    }
}

fn namespace_slots<D: StateDBProvider>(db: &D, id: BlockId) -> Result<Vec<(H256, U256)>>
where
    D::StateDBReadWrite: ProjectionSlots,
{
    let state = db.db_at(id)?.context("missing Tempo archive head")?;
    ensure!(
        state.read_account(tempo_projection::NAMESPACE)?.is_none(),
        "{}",
        tempo_projection::COLLISION
    );
    Ok(state.projection_slots()?)
}

/// Header repair preserves only the marker already committed with this block's state.
pub(super) fn refresh_header(db: &ArchiveStorage, info: &mut BlockInfo) -> Result<()> {
    tempo_projection::clear_coverage(info);
    if let Some(stored) = db.read_block_info(info.header.hash)? {
        tempo_projection::copy_coverage(&stored, info);
    }
    Ok(())
}

/// Advances only while the writer consumes blocks in height order. Its
/// attestation is part of the ordinary block-info commit and rewind.
pub(super) struct ProjectionCursor {
    baseline: Baseline,
    parent: Option<BlockInfo>,
}

impl ProjectionCursor {
    pub(super) fn open(command: &super::Command, db: &ArchiveStorage) -> Result<Option<Self>> {
        let Some(path) = &command.tempo_projection_baseline else {
            return Ok(None);
        };
        let chain_id = command.s3_chain_id.parse::<u64>()?;
        let baseline = Baseline::load(path, chain_id, &command.s3_version)?;
        let hash = db.read_latest_block_hash()?;
        let mut parent = if hash == H256::ZERO {
            None
        } else {
            Some(
                db.read_block_info(hash)?
                    .ok_or_else(|| anyhow::anyhow!("missing Tempo archive head {hash}"))?,
            )
        };
        if let Some(block) = &mut parent {
            if block.header.number <= baseline.anchor.block_number {
                let id = BlockId::Hash(hash.into());
                let slots = match db {
                    ArchiveStorage::RocksDB(db) => namespace_slots(db, id)?,
                    ArchiveStorage::MDBX(db) => namespace_slots(db, id)?,
                };
                if block.header.number == baseline.anchor.block_number {
                    baseline.check_block(block)?;
                    baseline.check_slots(slots)?;
                    baseline.anchor.stamp(block)?;
                } else {
                    ensure!(slots.is_empty(), "{}", tempo_projection::COLLISION);
                }
            } else {
                ensure!(
                    baseline.anchor.covers(block),
                    "Tempo archive has an uncovered head"
                );
            }
        }
        Ok(Some(Self { baseline, parent }))
    }

    pub(super) fn accept(&mut self, block: &mut BlockInfo, diff_parent_root: H256) -> Result<()> {
        if let Some(parent) = &self.parent {
            ensure!(
                diff_parent_root == parent.header.state_root,
                "Tempo archive diff parent root mismatch"
            );
            ensure!(
                parent.header.hash == block.header.parent_hash
                    && parent.header.number.checked_add(1) == Some(block.header.number),
                "disconnected Tempo projection import at {}",
                block.header.number
            );
        } else {
            ensure!(block.header.number == 0, "missing Tempo archive parent");
        }
        if block.header.number == self.baseline.anchor.block_number {
            ensure!(
                self.baseline.is_pre_fork(),
                "start from a complete post-T14 snapshot"
            );
            self.baseline.check_block(block)?;
            self.baseline.anchor.stamp(block)?;
        } else if block.header.number > self.baseline.anchor.block_number {
            self.baseline.advance(
                self.parent
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("missing Tempo projection parent"))?,
                block,
            )?;
        }
        self.parent = Some(block.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leafage_evm_storage::tempo_projection::COVERAGE_FIELD;

    #[test]
    fn only_tempo_clears_an_untrusted_header_field() {
        let mut header = BlockInfo::default();
        header
            .other
            .insert_value(COVERAGE_FIELD.into(), "upstream")
            .unwrap();
        let diff = BlockStorageDiff::default();
        for chain_id in ["1", "10", "unknown"] {
            Feed::new(chain_id, None)
                .prepare(&mut header, &diff)
                .unwrap();
            assert_eq!(header.other.get(COVERAGE_FIELD).unwrap(), "upstream");
        }
        for chain_id in ["4217", "42431"] {
            let mut tempo_header = header.clone();
            Feed::new(chain_id, None)
                .prepare(&mut tempo_header, &diff)
                .unwrap();
            assert!(!tempo_header.other.contains_key(COVERAGE_FIELD));
        }
    }
}
