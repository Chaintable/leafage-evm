//! Apertum archive replay through the shared PipelineChain RPC flow.

use super::apertum_replay::{ApertumBlock, ApertumReplayer};
use crate::pipeline::blocks::FetchedBlock;
use crate::pipeline::chain::{ChainReplay, PipelineChain, ReplayOptions, ReplayOutput};
use crate::pipeline::changes::LazyState;
use crate::pipeline::genesis::{genesis_output, GenesisOptions};
use alloy::primitives::B256;
use alloy::rpc::types::Block as RpcBlock;
use anyhow::{anyhow, Result};

use leafage_evm_storage::{EvmStorageRead, EvmStorageWrapper};
use leafage_evm_types::{BlockId, BlockInfo};
use std::sync::Arc;

pub(crate) struct ApertumPipeline;

type State<DB> = EvmStorageWrapper<<DB as EvmStorageRead>::StateDB>;

impl<DB> PipelineChain<DB> for ApertumPipeline
where
    DB: EvmStorageRead + Send + Sync + 'static,
    DB::StateDB: Send + 'static,
{
    type Replay = ApertumReplay<DB>;

    fn start(
        &self,
        db: &Arc<DB>,
        parent: &BlockInfo,
        options: ReplayOptions,
    ) -> Result<ApertumReplay<DB>> {
        let state = archive_state(db.as_ref(), parent)?;
        Ok(ApertumReplay {
            db: db.clone(),
            replayer: ApertumReplayer::new(state, options),
            parent_state_root: parent.header.state_root,
            parent_timestamp: parent.header.timestamp,
        })
    }

    fn genesis(
        &self,
        db: &Arc<DB>,
        info: &BlockInfo,
        block: &RpcBlock,
        options: ReplayOptions,
    ) -> Result<ReplayOutput> {
        let state = archive_state(db.as_ref(), info)?;
        anyhow::ensure!(
            block.header.hash == info.header.hash,
            "genesis hash mismatch"
        );
        // Original alloc storage keys plus the stateful precompile slots
        // configured by Apertum mainnet genesis (Subnet-EVM v1.15.0).
        let alloc: std::collections::BTreeMap<alloy::primitives::Address, Vec<B256>> =
            serde_json::from_str(include_str!("apertum_genesis_keys.json"))?;
        genesis_output(
            &alloc.keys().copied().collect::<Vec<_>>(),
            &state,
            block,
            options,
            GenesisOptions {
                storage_keys: Some(&alloc),
                strict: true,
                deduplicate_code: true,
            },
        )
    }
}

pub(crate) struct ApertumReplay<DB: EvmStorageRead> {
    db: Arc<DB>,
    replayer: ApertumReplayer<State<DB>>,
    /// Of the last block replayed.
    parent_state_root: B256,
    /// Timestamp of the parent of the next block to replay.
    parent_timestamp: u64,
}

impl<DB> ChainReplay for ApertumReplay<DB>
where
    DB: EvmStorageRead + Send + Sync + 'static,
{
    fn replay(&mut self, info: &BlockInfo, block: FetchedBlock) -> Result<ReplayOutput> {
        let state_root = block.block.header.state_root;
        let timestamp = block.block.header.timestamp;
        let output = self.replayer.replay(ApertumBlock {
            post_state: archive_state(self.db.as_ref(), info)?,
            parent_state: Some(Box::new(LazyState::new(
                self.db.clone(),
                info.header.parent_hash,
            ))),
            parent_state_root: self.parent_state_root,
            parent_timestamp: self.parent_timestamp,
            block,
        })?;
        self.parent_state_root = state_root;
        self.parent_timestamp = timestamp;
        Ok(output)
    }

    fn rebase(&mut self, info: &BlockInfo) -> Result<()> {
        self.replayer.rebase(archive_state(self.db.as_ref(), info)?);
        self.parent_state_root = info.header.state_root;
        self.parent_timestamp = info.header.timestamp;
        Ok(())
    }
}

/// The archive state after `info`: no OVM, slot keys hashed as they are.
fn archive_state<DB>(db: &DB, info: &BlockInfo) -> Result<State<DB>>
where
    DB: EvmStorageRead,
{
    let number = info.header.number;
    let state = db
        .state_at(BlockId::Hash(info.header.hash.into()))
        .map_err(|err| anyhow!("state of block {number}: {err}"))?
        .ok_or_else(|| anyhow!("the state of block {number} is not in the archive"))?;
    Ok(EvmStorageWrapper::new(state))
}
