use super::Command;
use alloy::primitives::B256;
use anyhow::{Context, Result};
use leafage_evm_storage::tempo_projection::Baseline;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Arc;

/// Remote block metadata can travel through the generic importer. Only this
/// database's live writer can issue coverage records with its local key.
pub(super) fn live_key(db: &Path, create: bool) -> Result<Option<B256>> {
    let path = db.join("tempo-projection.key");
    let parse = |bytes: &[u8]| B256::try_from(bytes).context("invalid Tempo projection key length");
    match fs::read(&path) {
        Ok(bytes) => return Ok(Some(parse(&bytes)?)),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    if !create {
        return Ok(None);
    }
    let mut key = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut key)?;
    let mut tmp = tempfile::NamedTempFile::new_in(db)?;
    tmp.write_all(&key)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(&path) {
        Ok(_) => {
            File::open(db)?.sync_all()?;
            Ok(Some(B256::from(key)))
        }
        Err(err) if err.error.kind() == ErrorKind::AlreadyExists => {
            Ok(Some(parse(&fs::read(&path)?)?))
        }
        Err(err) => Err(err.error.into()),
    }
}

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
