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
    use crate::{
        BlockContext, EvmStorageRead, EvmStorageWrite, MultiStorage, StateDB, StateDBProvider,
        StateDBWrapper, StateTree, StateTreeConfig, StorageKind,
    };
    use alloy::primitives::address;
    use leafage_evm_types::{AccountStorageDiff, BlockId, BlockNumberOrTag, IndexValuePair};
    use std::sync::Arc;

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

    fn tempo_storage<D: StateDBProvider>(
        db: D,
        config: StateTreeConfig,
        baseline: Option<Arc<Baseline>>,
    ) -> TempoStorage<D>
    where
        D::StateDBReadWrite: ProjectionSlots,
    {
        TempoStorage::attach(
            Arc::new(StateTree::new(db, config).unwrap()),
            baseline,
            Some(B256::with_last_byte(17)),
        )
        .unwrap()
    }

    fn pre_fork_baseline(base: &BlockInfo) -> Arc<Baseline> {
        Arc::new(Baseline {
            anchor: Anchor {
                chain_id: 42431,
                block_number: 0,
                block_hash: base.header.hash,
                state_root: base.header.state_root,
                stream_version: "projection-test-v1".into(),
            },
            namespace: NAMESPACE,
            projection_version: 1,
            proof: Some(vec![]),
            commitments: None,
            archive: None,
        })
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

    #[test]
    fn seed_snapshot_is_pinned_atomic_and_idempotent_on_both_backends() {
        use crate::{StateDBRead, StateDBWrite};
        let root = std::env::temp_dir().join(format!("leafage-tempo-seed-{}", std::process::id()));
        let at = block(103, 15, 14, activation(42431).unwrap());
        let key = keccak256(Address::with_last_byte(42));
        let other = B256::with_last_byte(41);
        let val = B256::with_last_byte(9);
        let manifest = root.join("baseline.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "chain_id": 42431, "block_number": 103, "block_hash": at.hash(),
                "state_root": at.header.state_root, "stream_version": "test-v1",
                "namespace": NAMESPACE, "projection_version": 1,
                "commitments": BTreeMap::from([(key, val), (other, val)]),
            }))
            .unwrap(),
        )
        .unwrap();
        let baseline = Baseline::open(&manifest, 42431).unwrap();
        let latest = BlockId::Number(BlockNumberOrTag::Latest);
        for kind in [StorageKind::Rocksdb, StorageKind::MDBX] {
            let path = root.join(format!("{kind:?}"));
            std::fs::create_dir_all(&path).unwrap();
            let store = MultiStorage::open(&path, 16, kind, false, false, false).unwrap();
            let db = || store.db_at(latest).unwrap().unwrap();
            let write = |key, value| {
                let state = db();
                let mut batch = state.prepare_write_batch().unwrap();
                state
                    .write_storage(&mut batch, NAMESPACE, key, 103, value)
                    .unwrap();
                state.commit(batch).unwrap();
            };
            assert!(baseline.seed_snapshot(&db()).is_err());
            let state = || store.state_at(latest).unwrap().unwrap();
            state()
                .update_block(at.clone(), Default::default())
                .unwrap();
            let mut wrong_pin = baseline.clone();
            wrong_pin.anchor.block_hash = B256::repeat_byte(1);
            assert!(wrong_pin.seed_snapshot(&db()).is_err());
            assert_eq!(db().read_storage(NAMESPACE, other).unwrap(), U256::ZERO);

            assert!(baseline
                .seed_snapshot(&db())
                .unwrap_err()
                .to_string()
                .contains("account marker"));
            {
                let state = db();
                let mut batch = state.prepare_write_batch().unwrap();
                for address in [key, other] {
                    state
                        .write_account(
                            &mut batch,
                            address,
                            103,
                            Some(leafage_evm_types::NewAccount {
                                address,
                                balance: U256::ZERO,
                                nonce: 0,
                                code_hash: keccak256([0xef]),
                            }),
                        )
                        .unwrap();
                }
                state.commit(batch).unwrap();
            }
            write(key, U256::from(77));
            assert!(baseline
                .seed_snapshot(&db())
                .unwrap_err()
                .to_string()
                .contains("conflicting Tempo projection snapshot slot"));
            assert_eq!(db().read_storage(NAMESPACE, other).unwrap(), U256::ZERO);
            assert_eq!(db().read_storage(NAMESPACE, key).unwrap(), U256::from(77));

            write(key, U256::from(9));
            baseline.seed_snapshot(&db()).unwrap();
            baseline.seed_snapshot(&db()).unwrap();
            assert_eq!(db().read_latest_block_hash().unwrap(), at.hash());
            baseline.check_seed(&db(), &at).unwrap();
            assert_eq!(
                state().storage_slots(B256::with_last_byte(42)).unwrap(),
                None
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mdbx_archive_keeps_projected_history_private_and_respects_the_snapshot_floor() {
        use crate::{MDBXArchiveOptions, MDBXArchiveStorage};
        let _guard = crate::db_impl::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let path =
            std::env::temp_dir().join(format!("leafage-tempo-mdbx-history-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let storage = Arc::new(MDBXArchiveStorage::open_with_options(
            &path,
            MDBXArchiveOptions {
                initial_size: 16 << 20,
                max_size: 64 << 20,
                growth_step: 4 << 20,
                ..Default::default()
            },
        ));
        let account = Address::with_last_byte(55);
        let key = keccak256(account);
        let fork = activation(42431).unwrap();
        let h4 = block(4, 4, 3, fork + 4);
        let h5 = block(5, 5, 4, fork + 5);
        for (info, val) in [(&h4, 7), (&h5, 9)] {
            let state = storage
                .state_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            state.update_block(info.clone(), row(key, val)).unwrap();
        }
        let id4 = BlockId::Hash(h4.hash().into());
        let id5 = BlockId::Hash(h5.hash().into());
        let raw4 = storage.db_at(id4).unwrap().unwrap();
        assert_eq!(raw4.read_storage_slots(keccak256(account)).unwrap(), None);
        assert_eq!(raw4.projection_slots().unwrap(), vec![(key, U256::from(7))]);
        drop(raw4);
        let baseline = Baseline {
            anchor: Anchor {
                chain_id: 42431,
                block_number: 5,
                block_hash: h5.hash(),
                state_root: h5.header.state_root,
                stream_version: "test-v1".into(),
            },
            namespace: NAMESPACE,
            projection_version: 1,
            proof: None,
            commitments: Some(BTreeMap::from([(key, B256::with_last_byte(9))])),
            archive: None,
        };
        let tree = tempo_storage(
            storage,
            StateTreeConfig::default(),
            Some(Arc::new(baseline)),
        );
        let old = tree.state_at(id4).unwrap().unwrap();
        let base = tree.state_at(id5).unwrap().unwrap();
        assert!(ProjectionState::config_commitment(&old, 42431, account)
            .unwrap_err()
            .to_string()
            .contains("DATA_UNAVAILABLE"));
        assert_eq!(
            ProjectionState::config_commitment(&base, 42431, account).unwrap(),
            B256::with_last_byte(9)
        );
        drop((old, base, tree));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_retained_overlay_cannot_bind_to_a_flushed_sibling_before_its_index_is_published() {
        let path = std::env::temp_dir().join(format!(
            "leafage-tempo-checkpoint-race-{}",
            std::process::id()
        ));
        let storage =
            MultiStorage::open(&path, 16, StorageKind::Rocksdb, false, false, false).unwrap();
        let disk = storage
            .state_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap();
        let fork = activation(42431).unwrap();
        let base = block(0, 1, 0, fork - 1);
        let baseline = pre_fork_baseline(&base);
        disk.update_block(base, Default::default()).unwrap();
        let tree = tempo_storage(
            storage,
            StateTreeConfig::new(5, 10, 10, 10, true),
            Some(baseline),
        );
        for n in 1..=2 {
            let info = block(n, n as u8 + 1, n as u8, fork + n);
            let diff = BlockStorageDiff {
                hash: info.header.state_root,
                parent_hash: B256::with_last_byte(n as u8),
                ..Default::default()
            };
            tree.update_block(info, diff).unwrap();
        }

        let account = Address::with_last_byte(42);
        let old_tip = BlockId::Hash(B256::with_last_byte(3).into());
        let pinned = tree.state_at(old_tip).unwrap().unwrap();
        assert_eq!(
            ProjectionState::config_commitment(&pinned, 42431, account).unwrap(),
            B256::ZERO
        );
        // Model the exact gap between StateTree's durable commit and ArcSwap publish.
        // Disk now holds the sibling of the old overlay's block 1.
        disk.update_block(block(1, 4, 1, fork + 1), row(keccak256(account), 99))
            .unwrap();
        assert_eq!(
            disk.storage(NAMESPACE, keccak256(account)).unwrap(),
            U256::from(99)
        );
        let during_publish = tree.state_at(old_tip).unwrap().unwrap();
        for view in [pinned, during_publish] {
            assert!(ProjectionState::config_commitment(&view, 42431, account)
                .unwrap_err()
                .to_string()
                .contains("DATA_UNAVAILABLE"));
        }
        drop(disk);
        drop(tree);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn archive_certification_checks_intermediate_values_and_the_live_handoff() {
        let _guard = crate::db_impl::ARCHIVE_DB_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path =
            std::env::temp_dir().join(format!("tempo-sparse-history-{}", std::process::id()));
        let store =
            MultiStorage::open(&path, 16, StorageKind::Rocksdb, true, false, false).unwrap();
        let tree = || Arc::new(StateTree::new(store.clone(), StateTreeConfig::default()).unwrap());
        let latest = BlockId::Number(BlockNumberOrTag::Latest);
        let account = Address::with_last_byte(11);
        let missing = Address::with_last_byte(22);
        let slot = keccak256(account);
        let fork = activation(42431).unwrap();
        let b = |n: u8| block(n.into(), n, n - 1, fork + u64::from(n));
        let word = B256::with_last_byte;
        let local_key = Some(word(17));
        let mut seed = (*pre_fork_baseline(&b(100))).clone();
        seed.anchor.block_number = 100;
        seed.proof = None;
        seed.commitments = Some(BTreeMap::from([(slot, word(7))]));
        seed.archive = Some(Archive {
            end_block: 102,
            end_hash: b(102).hash(),
            changes: BTreeMap::from([
                (slot, vec![(101, word(9)), (102, word(11))]),
                (keccak256(missing), vec![(101, word(4))]),
            ]),
        });
        // The original feed missed both changes at 101. The tip at 102 has
        // caught up, so checking only the final prefix would certify a bad read.
        let mut end_diff = row(slot, 11);
        end_diff.storage_diffs[0].diffs.push(IndexValuePair {
            index: keccak256(missing),
            value: U256::from(4),
        });
        for (n, diff) in [
            (100, row(slot, 7)),
            (101, Default::default()),
            (102, end_diff),
        ] {
            store
                .state_at(latest)
                .unwrap()
                .unwrap()
                .update_block(b(n), diff)
                .unwrap();
        }
        let coverage = Arc::new(seed.clone());
        let reader = TempoStorage::attach(tree(), Some(coverage.clone()), local_key).unwrap();
        let at = |n| {
            reader
                .state_at(BlockId::Hash(b(n).hash().into()))
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            ProjectionState::config_commitment(&at(100), 42431, account).unwrap(),
            word(7)
        );
        for a in [account, missing] {
            assert!(ProjectionState::config_commitment(&at(101), 42431, a)
                .unwrap_err()
                .to_string()
                .contains("DATA_UNAVAILABLE"));
        }
        assert_eq!(
            ProjectionState::config_commitment(&at(101), 42431, Address::ZERO).unwrap(),
            B256::ZERO
        );
        assert_eq!(
            ProjectionState::config_commitment(&at(102), 42431, account).unwrap(),
            word(11)
        );
        let tip = b(103);
        reader
            .update_block(
                tip.clone(),
                BlockStorageDiff {
                    hash: tip.header.state_root,
                    parent_hash: b(102).header.state_root,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            ProjectionState::config_commitment(&at(103), 42431, account).unwrap(),
            word(11)
        );
        drop(reader);
        // An additional expected tip slot is missing. It cannot seed live.
        seed.archive
            .as_mut()
            .unwrap()
            .changes
            .insert(keccak256(Address::ZERO), vec![(102, word(3))]);
        assert!(TempoStorage::attach(tree(), Some(Arc::new(seed)), local_key).is_err());
        let mut forged = b(103);
        forged
            .other
            .insert_value(COVERAGE_FIELD.into(), &coverage.anchor)
            .unwrap();
        store
            .state_at(latest)
            .unwrap()
            .unwrap()
            .update_block(forged, Default::default())
            .unwrap();
        let reader = TempoStorage::attach(tree(), Some(coverage), local_key).unwrap();
        let outside = reader.state_at(latest).unwrap().unwrap();
        assert!(ProjectionState::config_commitment(&outside, 42431, account)
            .unwrap_err()
            .to_string()
            .contains("DATA_UNAVAILABLE"));
        drop((outside, reader, store));
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn covered_hash_is_distinct_from_an_empty_slot_across_restart_and_reorg() {
        let path =
            std::env::temp_dir().join(format!("leafage-tempo-projection-{}", std::process::id()));
        let open =
            || MultiStorage::open(&path, 16, StorageKind::Rocksdb, false, false, false).unwrap();
        let id = |hash: u8| BlockId::Hash(B256::with_last_byte(hash).into());
        let t14 = activation(42431).unwrap();
        let base = block(0, 1, 0, t14 - 1);
        let a = Address::with_last_byte(0xa1);
        let key = keccak256(a);
        let baseline = pre_fork_baseline(&base);
        let cfg = StateTreeConfig::new(1, 10, 10, 10, true);
        {
            let db = open();
            let genesis = db
                .db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap();
            StateDBWrapper(genesis)
                .update_block(base.clone(), Default::default())
                .unwrap();
            let tree = tempo_storage(db, cfg.clone(), Some(baseline.clone()));
            let first = block(1, 2, 1, t14);
            let mut first_diff = row(key, 7);
            assert!(tree
                .update_block(first.clone(), first_diff.clone())
                .is_err());
            first_diff.hash = first.header.state_root;
            assert!(tree
                .update_block(first.clone(), first_diff.clone())
                .is_err());
            first_diff.parent_hash = base.header.state_root;
            tree.update_block(first, first_diff).unwrap();
            let at = tree.state_at(id(2)).unwrap().unwrap();
            assert_eq!(
                ProjectionState::config_commitment(&at, 42431, a).unwrap(),
                B256::with_last_byte(7)
            );
            assert_eq!(
                ProjectionState::config_commitment(&at, 42431, Address::ZERO).unwrap(),
                B256::ZERO
            );
            assert!(at
                .basic(NAMESPACE)
                .unwrap_err()
                .to_string()
                .contains(COLLISION));
            assert!(at.basic_many(&[B256::ZERO, NAMESPACE]).is_err());
            assert!(at.storage(NAMESPACE, key).is_err());
            assert!(at
                .storage_many(&[(B256::ZERO, key), (NAMESPACE, key)])
                .is_err());
            assert!(at.storage_slots(NAMESPACE).is_err());
            // A competing block at this height wins. Only the new canonical
            // hash may serve a commitment and the detached value cannot leak.
            let sibling = block(1, 3, 1, t14);
            let mut new_diff = row(key, 8);
            new_diff.storage_diffs[0].diffs.push(IndexValuePair {
                index: keccak256(Address::ZERO),
                value: U256::from(11),
            });
            new_diff.hash = sibling.header.state_root;
            new_diff.parent_hash = base.header.state_root;
            tree.update_block(sibling.clone(), new_diff).unwrap();
            let stale = tree.state_at(id(2)).unwrap().unwrap();
            assert!(ProjectionState::config_commitment(&stale, 42431, a).is_err());
            tree.update_block(
                block(2, 4, 3, t14 + 1),
                BlockStorageDiff {
                    hash: B256::with_last_byte(4),
                    parent_hash: sibling.header.state_root,
                    ..Default::default()
                },
            )
            .unwrap();
            // This request pinned the displaced block when its slot was absent.
            // Its flat disk checkpoint moved; never return the new sibling's 11.
            assert!(ProjectionState::config_commitment(&at, 42431, Address::ZERO)
                .unwrap_err()
                .to_string()
                .contains("DATA_UNAVAILABLE"));
            let at = tree.state_at(id(4)).unwrap().unwrap();
            assert_eq!(
                ProjectionState::config_commitment(&at, 42431, Address::ZERO).unwrap(),
                B256::with_last_byte(11)
            );
            assert_eq!(
                ProjectionState::config_commitment(&at, 42431, a).unwrap(),
                B256::with_last_byte(8)
            );
        }
        {
            let tree = tempo_storage(open(), cfg.clone(), Some(baseline.clone()));
            let at = tree.state_at(id(3)).unwrap().unwrap();
            assert_eq!(
                ProjectionState::config_commitment(&at, 42431, a).unwrap(),
                B256::with_last_byte(8)
            );
        }
        {
            let tree = TempoStorage::attach(
                Arc::new(StateTree::new(open(), cfg.clone()).unwrap()),
                Some(baseline),
                Some(B256::with_last_byte(99)),
            )
            .unwrap();
            let at = tree.state_at(id(3)).unwrap().unwrap();
            assert!(ProjectionState::config_commitment(&at, 42431, a)
                .unwrap_err()
                .to_string()
                .contains("DATA_UNAVAILABLE"));
        }
        {
            let tree = tempo_storage(open(), cfg, None);
            let at = tree.state_at(id(3)).unwrap().unwrap();
            assert!(ProjectionState::config_commitment(&at, 42431, a)
                .unwrap_err()
                .to_string()
                .contains("DATA_UNAVAILABLE"));
        }
        std::fs::remove_dir_all(path).unwrap();
    }
}
