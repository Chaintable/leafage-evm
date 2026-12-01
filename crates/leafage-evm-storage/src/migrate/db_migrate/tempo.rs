use super::DBSource;
use crate::db::{StateDBProvider, StateDBRead, StateDBWrite};
use crate::db_impl::MultiStorage;
use crate::tempo_projection::Baseline;
use anyhow::{Context, Result};
use leafage_evm_types::{BlockId, BlockNumberOrTag};

impl DBSource {
    /// Publish the pinned head only once the copied data and the complete
    /// commitment seed can be served together. A partial import can be retried.
    pub fn migrate_tempo(&self, baseline: &Baseline) -> Result<()> {
        let latest = BlockId::Number(BlockNumberOrTag::Latest);
        let src = self.src.db_at(latest)?.context("missing source database")?;
        let head = src
            .read_block_info(src.read_latest_block_hash()?)?
            .context("missing source head")?;
        baseline.check_block(&head)?;
        baseline.check_import_namespace(&src)?;
        let dst = self
            .dst
            .db_at(latest)?
            .context("missing destination database")?;
        baseline.check_import_namespace(&dst)?;
        let current = dst.read_latest_block_hash()?;
        if !current.is_zero() {
            let info = dst
                .read_block_info(current)?
                .context("missing destination head")?;
            baseline.check_block(&info)?;
        }
        // Release any snapshot read transactions before loading the bulk data.
        drop(src);
        drop(dst);

        let publish_head = || {
            let src = self.src.db_at(latest)?.context("missing source database")?;
            let mut head = src
                .read_block_info(src.read_latest_block_hash()?)?
                .context("missing source head")?;
            let dst = self
                .dst
                .db_at(latest)?
                .context("missing destination database")?;
            let mut batch = dst.prepare_write_batch()?;
            baseline.check_import_namespace(&dst)?;
            baseline.write_seed(&dst, &mut batch, &mut head)?;
            dst.write_latest_block_hash(&mut batch, head.hash())?;
            dst.write_block_info(&mut batch, head)?;
            dst.commit(batch)?;
            Ok(())
        };
        match &self.dst {
            MultiStorage::RocksDBState(dst) => self.migrate_bulk(dst, publish_head),
            _ => {
                self.migrate_account()?;
                self.migrate_code()?;
                self.migrate_storage()?;
                self.migrate_block_hashes()?;
                publish_head()
            }
        }
    }
}
