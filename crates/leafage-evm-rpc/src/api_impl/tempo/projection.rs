//! Read Tempo's writer projection through the ordinary state selected by the RPC.
use alloy::primitives::{b256, keccak256, Address, Bytes, B256};
use alloy_trie::{proof::verify_proof, Nibbles};
use anyhow::{anyhow, bail, ensure, Context, Result};
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead, StateDB};
use leafage_evm_types::{BlockId, BlockInfo, BlockNumberOrTag};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::File,
    io::BufReader,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
};

pub(super) const NAMESPACE: B256 =
    b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");
const COLLISION: &str = "TEMPO_PROJECTION_NAMESPACE_COLLISION";
const UNAVAILABLE: &str = "TEMPO_PROJECTION_DATA_UNAVAILABLE";

pub(super) fn check_public_address(account: Address) -> Result<()> {
    ensure!(keccak256(account) != NAMESPACE, "{COLLISION}");
    Ok(())
}

#[derive(Deserialize)]
struct Manifest {
    chain_id: u64,
    block_number: u64,
    block_hash: B256,
    state_root: B256,
    stream_version: String,
    namespace: B256,
    projection_version: u64,
    proof: Option<Vec<Bytes>>,
    commitments: Option<BTreeMap<B256, B256>>,
    archive: Option<Archive>,
}

#[derive(Deserialize)]
struct Archive {
    end_block: u64,
    end_hash: B256,
    changes: BTreeMap<B256, Vec<(u64, B256)>>,
    /// Hashes descending from the certified end, resolved only for interior queries.
    #[serde(skip)]
    ancestors: Mutex<Vec<B256>>,
}

impl Manifest {
    fn validate(&self, chain_id: u64) -> Result<()> {
        ensure!(
            self.chain_id == chain_id && !self.stream_version.trim().is_empty(),
            "invalid Tempo writer chain or stream version"
        );
        ensure!(
            self.namespace == NAMESPACE && self.projection_version == 1,
            "unknown Tempo projection format"
        );
        ensure!(!self.block_hash.is_zero(), "missing Tempo baseline hash");
        match (&self.proof, &self.commitments) {
            (Some(proof), None) => {
                verify_proof(self.state_root, Nibbles::unpack(NAMESPACE), None, proof)
                    .context("invalid Tempo baseline exclusion proof")?
            }
            (None, Some(values)) => ensure!(
                values.values().all(|v| !v.is_zero()),
                "zero in complete Tempo baseline"
            ),
            _ => bail!("expected an exclusion proof or a complete commitment snapshot"),
        }
        if let Some(archive) = &self.archive {
            ensure!(
                archive.end_block >= self.block_number
                    && !archive.end_hash.is_zero()
                    && (archive.end_block != self.block_number
                        || archive.end_hash == self.block_hash),
                "invalid Tempo archive end"
            );
            for history in archive.changes.values() {
                let mut last = self.block_number;
                for &(height, value) in history {
                    ensure!(
                        height > last && height <= archive.end_block && !value.is_zero(),
                        "invalid Tempo commitment history"
                    );
                    last = height;
                }
            }
        }
        Ok(())
    }

    fn check_anchor(&self, block: &BlockInfo) -> Result<()> {
        ensure!(
            block.header.number == self.block_number
                && block.header.hash == self.block_hash
                && block.header.state_root == self.state_root
                && TempoHardfork::for_chain(self.chain_id, block.header.timestamp).is_t14()
                    == self.commitments.is_some(),
            "Tempo baseline header or fork mismatch"
        );
        Ok(())
    }

    fn expected(&self, slot: &B256, height: u64) -> B256 {
        if let Some(history) = self.archive.as_ref().and_then(|a| a.changes.get(slot)) {
            let len = history.partition_point(|(number, _)| *number <= height);
            if let Some(&(_, value)) = history[..len].last() {
                return value;
            }
        }
        self.commitments
            .as_ref()
            .and_then(|values| values.get(slot))
            .copied()
            .unwrap_or_default()
    }
}

impl Archive {
    fn check_interior(
        &self,
        db: &impl BlockIndex,
        baseline: &Manifest,
        block: &BlockInfo,
    ) -> Result<()> {
        let distance = usize::try_from(self.end_block - baseline.block_number)?;
        let mut hashes = self
            .ancestors
            .lock()
            .map_err(|_| anyhow!("Tempo ancestry lock poisoned"))?;
        while hashes.len() < distance {
            let expected_hash = hashes.last().copied().unwrap_or(self.end_hash);
            let number = self.end_block - hashes.len() as u64;
            let block = db
                .get_block_by_id_arc(BlockId::Hash(expected_hash.into()))?
                .context("incomplete Tempo archive ancestry")?;
            ensure!(
                block.header.number == number && block.header.hash == expected_hash,
                "disconnected Tempo ancestor at {number}"
            );
            hashes.push(block.header.parent_hash);
        }
        ensure!(
            hashes.last() == Some(&baseline.block_hash),
            "Tempo archive does not descend from its baseline"
        );
        let index = usize::try_from(self.end_block - block.header.number - 1)?;
        ensure!(
            hashes[index] == block.header.hash,
            "selected block is outside Tempo archive ancestry"
        );
        Ok(())
    }
}

struct Cached {
    // Keeping the old inode open prevents reuse between atomic replacements.
    file: File,
    manifest: Arc<Manifest>,
}

pub(super) struct Source<DB> {
    path: Option<PathBuf>,
    chain_id: u64,
    db: DB,
    cache: Mutex<Option<Cached>>,
}

impl<DB: EvmStorageRead + BlockIndex + Send + Sync + 'static> Source<DB> {
    pub(super) fn open(path: Option<PathBuf>, chain_id: u64, db: DB) -> Arc<Self> {
        Arc::new(Self {
            path,
            chain_id,
            db,
            cache: Mutex::new(None),
        })
    }

    fn manifest(&self) -> Result<Arc<Manifest>> {
        let path = self
            .path
            .as_ref()
            .context("missing trusted Tempo projection manifest")?;
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let incoming = file.metadata()?;
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| anyhow!("Tempo manifest lock poisoned"))?;
        if let Some(cached) = &*cache {
            let old = cached.file.metadata()?;
            if (old.dev(), old.ino()) == (incoming.dev(), incoming.ino()) {
                return Ok(cached.manifest.clone());
            }
        }
        let parsed: Manifest = serde_json::from_reader(BufReader::new(&file))?;
        parsed.validate(self.chain_id)?;
        let manifest = Arc::new(parsed);
        *cache = Some(Cached {
            file,
            manifest: manifest.clone(),
        });
        Ok(manifest)
    }

    fn covered(&self, block: &BlockInfo, manifest: &Manifest) -> Result<()> {
        let height = block.header.number;
        let latest = self
            .db
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))?
            .context("missing canonical Tempo head")?;
        let head = latest.block_info_arc()?;
        ensure!(
            height <= head.header.number && latest.block_hash(height)? == block.header.hash,
            "noncanonical selected Tempo block"
        );
        if height == manifest.block_number {
            return manifest.check_anchor(block);
        }
        let archive = manifest
            .archive
            .as_ref()
            .context("outside Tempo baseline")?;
        ensure!(
            height > manifest.block_number && height <= archive.end_block,
            "outside certified Tempo archive"
        );
        ensure!(
            archive.end_block <= head.header.number
                && latest.block_hash(archive.end_block)? == archive.end_hash,
            "noncanonical Tempo archive end"
        );

        // Snapshot stores may have pruned the anchor header. An independently
        // certified end hash still identifies that exact snapshot and its complete values.
        let anchor = self
            .db
            .get_block_by_id_arc(BlockId::Hash(manifest.block_hash.into()))?;
        let canonical_anchor = latest.block_hash(manifest.block_number)?;
        if height == archive.end_block {
            ensure!(
                canonical_anchor.is_zero() || canonical_anchor == manifest.block_hash,
                "noncanonical Tempo baseline"
            );
            if let Some(anchor) = anchor {
                manifest.check_anchor(&anchor)?;
            }
            return Ok(());
        }
        ensure!(
            canonical_anchor == manifest.block_hash,
            "noncanonical Tempo baseline"
        );
        manifest.check_anchor(anchor.context("missing Tempo baseline header")?.as_ref())?;
        archive.check_interior(&self.db, manifest, block)
    }

    fn view(&self, block: &BlockInfo) -> Result<Option<Arc<Manifest>>> {
        if !TempoHardfork::for_chain(self.chain_id, block.header.timestamp).is_t14() {
            return Ok(None);
        }
        let manifest = self.manifest()?;
        self.covered(block, &manifest)?;
        Ok(Some(manifest))
    }

    pub(super) fn read_account(
        self: &Arc<Self>,
        state: DB::StateDB,
    ) -> impl Fn(Address) -> Result<B256> + Send + Sync + 'static {
        let source = self.clone();
        // Reuse the EVM's selected header even if the disk checkpoint advances.
        // All workers share the evidence loaded by the first commitment read.
        let pinned = OnceLock::new();
        move |account| {
            let pinned = pinned.get_or_init(|| {
                let block = state
                    .block_info_arc()
                    .map_err(|e| format!("{UNAVAILABLE}: {e}"))?;
                source
                    .view(&block)
                    .map(|manifest| (block.clone(), manifest))
                    .map_err(|e| {
                        format!(
                            "{UNAVAILABLE}: block {} {}: {e:#}",
                            block.header.number, block.header.hash
                        )
                    })
            });
            let (block, manifest) = pinned.as_ref().map_err(|err| anyhow!("{err}"))?;
            let Some(manifest) = manifest else {
                return Ok(B256::ZERO);
            };
            check_public_address(account)?;
            let slot = keccak256(account);
            let io = |err| {
                anyhow!(
                    "{UNAVAILABLE}: block {} {}: {err}",
                    block.header.number,
                    block.header.hash
                )
            };
            ensure!(state.basic(NAMESPACE).map_err(io)?.is_none(), "{COLLISION}");
            let value = B256::from(
                state
                    .storage(NAMESPACE, slot)
                    .map_err(io)?
                    .to_be_bytes::<32>(),
            );
            ensure!(
                value == manifest.expected(&slot, block.header.number),
                "{UNAVAILABLE}: block {} {} slot {slot}",
                block.header.number,
                block.header.hash
            );
            Ok(value)
        }
    }
}
