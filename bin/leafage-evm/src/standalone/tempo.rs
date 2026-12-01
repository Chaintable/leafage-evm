use super::Command;
use anyhow::Result;
use leafage_evm_storage::tempo_projection::Baseline;
use std::sync::Arc;

impl Command {
    pub(super) fn tempo_projection(&self, tempo: bool) -> Result<Option<Arc<Baseline>>> {
        let Some(path) = self.tempo_projection_baseline.as_ref() else {
            return Ok(None);
        };
        anyhow::ensure!(tempo, "Tempo baseline requires --evm-type tempo");
        let baseline = match self.kafka_s3_config.as_ref() {
            Some(feed) => {
                anyhow::ensure!(
                    feed.s3_chain_id == self.chain_cfg.to_string(),
                    "Tempo S3 feed chain mismatch"
                );
                Baseline::load(path, self.chain_cfg, &feed.version)?
            }
            None => {
                anyhow::ensure!(
                    self.rpc_addr.is_none(),
                    "the HTTP updater cannot attest a Tempo projection stream"
                );
                Baseline::open(path, self.chain_cfg)?
            }
        };
        Ok(Some(Arc::new(baseline)))
    }
}
