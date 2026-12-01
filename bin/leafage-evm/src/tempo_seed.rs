use anyhow::{ensure, Context, Result};
use clap::Parser;
use leafage_evm_storage::tempo_projection::Baseline;
use leafage_evm_storage::{MultiStorage, StateDBProvider, StorageKind};
use leafage_evm_types::{BlockId, BlockNumberOrTag};
use std::path::PathBuf;

#[derive(Debug, Parser)]
pub struct Command {
    /// Path to an offline snapshot database at the manifest's block.
    #[arg(long)]
    db_path: PathBuf,

    /// The snapshot's storage engine.
    #[arg(long, default_value = "rocksdb")]
    db_type: StorageKind,

    /// Trusted complete post-T14 commitment export for that block.
    #[arg(long)]
    manifest: PathBuf,
}

impl Command {
    pub fn run(self) -> Result<()> {
        let baseline = Baseline::read(&self.manifest)?;
        let marker = match self.db_type {
            StorageKind::Rocksdb => "CURRENT",
            StorageKind::MDBX => "mdbx.dat",
        };
        ensure!(
            self.db_path.join(marker).is_file(),
            "no {:?} snapshot found at {}",
            self.db_type,
            self.db_path.display(),
        );
        ensure!(
            !self.db_path.join("LEAFAGE_ARCHIVE_SCHEMA").exists(),
            "tempo-seed requires a snapshot database",
        );
        let storage = MultiStorage::open(&self.db_path, 64, self.db_type, false, false, false)?;
        let state = storage
            .db_at(BlockId::Number(BlockNumberOrTag::Latest))?
            .context("missing Tempo snapshot state")?;
        baseline.seed_snapshot(&state)
    }
}
