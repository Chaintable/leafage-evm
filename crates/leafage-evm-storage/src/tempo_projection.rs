//! Tempo's V1 projection stores a configurable account's extension in already-hashed storage.
use crate::db::{StateDBRead, StateDBWrite};
use crate::StorageError;
mod live;
use alloy::primitives::{b256, keccak256, Address, Bytes, B256};
use alloy_trie::{proof::verify_proof, Nibbles};
use anyhow::{bail, ensure, Context, Result};
use leafage_evm_types::{BlockInfo, BlockStorageDiff, U256};
pub use live::{TempoState, TempoStorage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub(crate) const NAMESPACE: B256 =
    b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");
const COLLISION: &str = "TEMPO_PROJECTION_NAMESPACE_COLLISION";
/// Local coverage seal written only by the versioned live updater.
pub const COVERAGE_FIELD: &str = "_leafageTempoProjectionV1";

/// The operator binds this proof or complete snapshot to a specific versioned writer feed.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Baseline {
    #[serde(flatten)]
    anchor: Anchor,
    namespace: B256,
    projection_version: u64,
    #[serde(default)]
    proof: Option<Vec<Bytes>>,
    /// Complete nonzero projection keyed by the already hashed 20-byte account.
    #[serde(default)]
    commitments: Option<BTreeMap<B256, B256>>,
    /// Independently obtained complete writer changes after the anchor.
    archive: Option<Archive>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Archive {
    end_block: u64,
    end_hash: B256,
    changes: BTreeMap<B256, Vec<(u64, B256)>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct Anchor {
    chain_id: u64,
    block_number: u64,
    block_hash: B256,
    state_root: B256,
    stream_version: String,
}

pub fn activation(chain_id: u64) -> Option<u64> {
    match chain_id {
        4217 => Some(1796742000),
        42431 => Some(1795532400),
        _ => None,
    }
}

pub fn check_public_address(chain_id: u64, address: Address) -> Result<()> {
    ensure!(
        activation(chain_id).is_none() || keccak256(address) != NAMESPACE,
        "{COLLISION}"
    );
    Ok(())
}

impl Baseline {
    pub fn load(path: &std::path::Path, chain_id: u64, stream_version: &str) -> Result<Self> {
        let baseline = Self::open(path, chain_id)?;
        ensure!(
            baseline.anchor.stream_version == stream_version,
            "Tempo projection feed version mismatch"
        );
        Ok(baseline)
    }

    /// Read an anchor for an already attested offline archive. No updater is
    /// attached in this mode so there is no live stream to authenticate.
    pub fn open(path: &std::path::Path, chain_id: u64) -> Result<Self> {
        let baseline = Self::read(path)?;
        ensure!(
            baseline.anchor.chain_id == chain_id,
            "Tempo projection chain ID mismatch"
        );
        Ok(baseline)
    }

    pub fn read(path: &std::path::Path) -> Result<Self> {
        let baseline: Self = serde_json::from_reader(std::fs::File::open(path)?)?;
        ensure!(
            baseline.projection_version == 1 && baseline.namespace == NAMESPACE,
            "unknown Tempo projection format"
        );
        ensure!(
            activation(baseline.anchor.chain_id).is_some(),
            "Tempo projection chain ID mismatch"
        );
        ensure!(
            !baseline.anchor.stream_version.is_empty(),
            "Tempo projection feed version mismatch"
        );
        match (&baseline.proof, &baseline.commitments) {
            (Some(proof), None) => verify_proof(
                baseline.anchor.state_root,
                Nibbles::unpack(NAMESPACE),
                None,
                proof,
            )
            .context("invalid Tempo projection baseline exclusion proof")?,
            (None, Some(slots)) => ensure!(
                slots.values().all(|value| *value != B256::ZERO),
                "zero value in complete Tempo commitment snapshot"
            ),
            _ => {
                bail!("supply one pre-T14 exclusion proof or complete post-T14 commitment snapshot")
            }
        }
        if let Some(archive) = &baseline.archive {
            ensure!(
                archive.end_block >= baseline.anchor.block_number,
                "invalid Tempo archive end"
            );
            for history in archive.changes.values() {
                let mut last = baseline.anchor.block_number;
                for &(height, value) in history {
                    ensure!(
                        height > last && height <= archive.end_block && value != B256::ZERO,
                        "invalid Tempo archive commitment change"
                    );
                    last = height;
                }
            }
        }
        Ok(baseline)
    }

    fn is_pre_fork(&self) -> bool {
        self.proof.is_some()
    }

    fn check_block(&self, block: &BlockInfo) -> Result<()> {
        ensure!(
            block.header.number == self.anchor.block_number
                && block.header.hash == self.anchor.block_hash
                && block.header.state_root == self.anchor.state_root,
            "Tempo projection baseline block mismatch"
        );
        let t14 =
            block.header.timestamp >= activation(self.anchor.chain_id).expect("validated chain");
        ensure!(
            t14 == self.commitments.is_some(),
            "Tempo projection baseline fork mismatch"
        );
        Ok(())
    }

    fn check_seed(
        &self,
        db: &(impl StateDBRead + ProjectionSlots),
        block: &BlockInfo,
    ) -> Result<()> {
        self.check_block(block)?;
        ensure!(db.read_account(NAMESPACE)?.is_none(), "{COLLISION}");
        let actual: BTreeMap<_, _> = db
            .projection_slots()?
            .into_iter()
            .map(|(k, v)| (k, B256::from(v.to_be_bytes::<32>())))
            .collect();
        if let Some(expected) = &self.commitments {
            ensure!(
                &actual == expected,
                "incomplete or mismatched Tempo commitment snapshot"
            );
        } else {
            ensure!(actual.is_empty(), "{COLLISION}");
        }
        Ok(())
    }

    /// Fill the reserved storage of an offline snapshot at the manifest's pinned block.
    pub fn seed_snapshot(
        &self,
        db: &(impl StateDBRead + StateDBWrite + ProjectionSlots),
    ) -> Result<()> {
        let hash = db.read_latest_block_hash()?;
        ensure!(
            hash == self.anchor.block_hash,
            "Tempo projection baseline block mismatch"
        );
        let block = db
            .read_block_info(hash)
            .context("cannot decode the head of the Tempo snapshot database")?
            .context("missing Tempo snapshot head")?;
        self.check_block(&block)?;
        let expected = self
            .commitments
            .as_ref()
            .context("tempo-seed requires a complete post-T14 commitment snapshot")?;
        ensure!(db.read_account(NAMESPACE)?.is_none(), "{COLLISION}");
        // Every registered account has the protocol marker. An archive opened as a
        // snapshot cannot resolve that account using an unversioned address key.
        if let Some(key) = expected.keys().next() {
            ensure!(
                db.read_account(*key)?.is_some_and(|account| account.code_hash == keccak256([0xef])),
                "missing Tempo account marker in snapshot; verify the snapshot database and manifest"
            );
        }
        let mut missing: BTreeMap<_, _> = expected.iter().collect();
        for (key, value) in db.projection_slots()? {
            ensure!(
                missing.remove(&key) == Some(&B256::from(value.to_be_bytes::<32>())),
                "conflicting Tempo projection snapshot slot {key}"
            );
        }
        if !missing.is_empty() {
            let mut batch = db.prepare_write_batch()?;
            for (key, value) in missing {
                db.write_storage(
                    &mut batch,
                    NAMESPACE,
                    *key,
                    block.header.number,
                    U256::from_be_bytes(value.0),
                )?;
            }
            db.commit(batch)?;
        }
        Ok(())
    }

    fn expected_at(&self, slot: &B256, height: u64) -> B256 {
        if let Some(history) = self
            .archive
            .as_ref()
            .and_then(|archive| archive.changes.get(slot))
        {
            let count = history.partition_point(|(number, _)| *number <= height);
            if let Some((_, value)) = history[..count].last() {
                return *value;
            }
        }
        self.commitments
            .as_ref()
            .and_then(|seed| seed.get(slot))
            .copied()
            .unwrap_or_default()
    }
}

fn validate_diff(chain_id: u64, block: &BlockInfo, diff: &BlockStorageDiff) -> Result<()> {
    ensure!(
        diff.hash == block.header.state_root,
        "Tempo projection diff does not match the block state root"
    );
    if block.header.number == 0 {
        ensure!(
            diff.parent_hash == alloy_trie::EMPTY_ROOT_HASH,
            "invalid Tempo genesis parent state root"
        );
    }
    ensure!(
        diff.new_accounts.iter().all(|a| a.address != NAMESPACE)
            && !diff.deleted_accounts.contains(&NAMESPACE),
        "{COLLISION}"
    );
    let mut groups = diff.storage_diffs.iter().filter(|g| g.address == NAMESPACE);
    if let Some(group) = groups.next() {
        ensure!(
            diff.hash != diff.parent_hash,
            "Tempo projection changed under an unchanged state root"
        );
        ensure!(
            block.header.timestamp >= activation(chain_id).context("unknown Tempo chain ID")?,
            "{COLLISION}"
        );
        ensure!(
            groups.next().is_none() && !group.diffs.is_empty(),
            "invalid Tempo projection group"
        );
        let mut keys = HashSet::new();
        for row in &group.diffs {
            ensure!(
                row.value != U256::ZERO && keys.insert(row.index),
                "zero or duplicate Tempo projection slot"
            );
        }
    }
    Ok(())
}

impl Anchor {
    fn matches(&self, block: &BlockInfo) -> bool {
        block.header.number == self.block_number
            && block.header.hash == self.block_hash
            && block.header.state_root == self.state_root
    }
}

/// Read only the reserved raw-storage prefix when validating a snapshot.
pub trait ProjectionSlots {
    fn projection_slots(&self) -> Result<Vec<(B256, U256)>, StorageError>;
}

/// Private extension of a Tempo view, separate from public account and storage reads.
pub trait ProjectionState {
    fn config_commitment(&self, chain_id: u64, account: Address) -> Result<B256>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;
    use leafage_evm_types::{AccountStorageDiff, IndexValuePair};

    fn block(number: u64, hash: u8, parent: u8, timestamp: u64) -> BlockInfo {
        let mut info = BlockInfo::default();
        info.inner.header.inner.number = number;
        info.inner.header.hash = B256::with_last_byte(hash);
        info.inner.header.inner.parent_hash = B256::with_last_byte(parent);
        info.inner.header.inner.timestamp = timestamp;
        info.inner.header.inner.state_root = B256::with_last_byte(hash);
        info
    }

    fn row(key: B256, value: u64) -> BlockStorageDiff {
        BlockStorageDiff {
            hash: B256::with_last_byte(1),
            storage_diffs: vec![AccountStorageDiff {
                address: NAMESPACE,
                diffs: vec![IndexValuePair {
                    index: key,
                    value: U256::from(value),
                }],
            }],
            ..Default::default()
        }
    }

    #[test]
    fn wire_and_invalid_transitions() {
        let address = address!("06fd9c034a80970c1497d0ed1852351e20bc7228");
        let key = keccak256(address);
        assert_eq!(
            key,
            b256!("a2a8232c45697aa7f11f4275192033dddb7cb35aec2faaffaf0c83810ba9f394")
        );
        assert_eq!(
            NAMESPACE,
            keccak256(b"chaintable/tempo/config-commitment/v1")
        );
        let t14 = activation(42431).unwrap();
        let info = block(1, 1, 0, t14);
        assert!(validate_diff(42431, &block(0, 0, 0, t14 - 1), &row(key, 1)).is_err());
        assert!(validate_diff(42431, &info, &row(key, 0)).is_err());
        let mut diff = row(key, 7);
        let group = diff.storage_diffs[0].clone();
        diff.storage_diffs[0].diffs.extend(group.diffs.clone());
        assert!(validate_diff(42431, &info, &diff).is_err());
        diff.storage_diffs = vec![group.clone(), group];
        assert!(validate_diff(42431, &info, &diff).is_err());
        diff = BlockStorageDiff {
            hash: info.header.state_root,
            deleted_accounts: vec![NAMESPACE],
            ..Default::default()
        };
        assert!(validate_diff(42431, &info, &diff)
            .unwrap_err()
            .to_string()
            .contains(COLLISION));
    }

    #[test]
    fn manifest_requires_a_valid_proof_chain_and_feed() {
        let path =
            std::env::temp_dir().join(format!("leafage-tempo-proof-{}.json", std::process::id()));
        let mut manifest = serde_json::json!({
            "chain_id": 42431, "block_number": 9, "block_hash": B256::with_last_byte(9),
            "state_root": alloy_trie::EMPTY_ROOT_HASH, "stream_version": "test-v1",
            "namespace": NAMESPACE, "projection_version": 1, "proof": [],
        });
        let save = |value: &serde_json::Value| {
            std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap()
        };
        save(&manifest);
        assert!(Baseline::load(&path, 42431, "test-v1")
            .unwrap()
            .is_pre_fork());
        assert!(Baseline::load(&path, 4217, "test-v1").is_err());
        assert!(Baseline::load(&path, 42431, "v0").is_err());
        manifest["state_root"] = serde_json::json!(B256::with_last_byte(5));
        save(&manifest);
        assert!(Baseline::read(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
