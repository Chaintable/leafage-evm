//! Run the offline seed command against the two supported snapshot engines and
//! their archive counterparts, which use different keys in similarly named tables.
use alloy::primitives::{b256, keccak256, Address, B256, U256};
use leafage_evm_storage::{
    tempo_projection::ProjectionSlots, EvmStorageWrite, MultiStorage, StateDBProvider, StateDBRead,
    StateDBWrapper, StorageKind,
};
use leafage_evm_types::{BlockId, BlockInfo, BlockStorageDiff, NewAccount};
use std::{collections::BTreeMap, fs, path::Path, process::Command};

const NAMESPACE: B256 = b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");

#[test]
fn seed_cli_writes_snapshots_and_rejects_archive_keys() {
    let dir = tempfile::tempdir().unwrap();
    let mut block = BlockInfo::default();
    block.inner.header.inner.number = 103;
    block.inner.header.inner.timestamp = 1_795_532_400;
    block.inner.header.inner.state_root = B256::repeat_byte(0x55);
    block.inner.header.hash = B256::repeat_byte(0x33);
    let slot = keccak256(Address::with_last_byte(42));
    let manifest = dir.path().join("baseline.json");
    let write_manifest = |slots: BTreeMap<B256, B256>| {
        fs::write(
            &manifest,
            serde_json::to_vec(&serde_json::json!({
                "chain_id": 42431, "stream_version": "v1", "projection_version": 1,
                "namespace": NAMESPACE, "block_number": block.header.number,
                "block_hash": block.hash(), "state_root": block.header.state_root, "commitments": slots,
            })).unwrap(),
        ).unwrap();
    };
    for (kind, label) in [
        (StorageKind::Rocksdb, "rocksdb"),
        (StorageKind::MDBX, "mdbx"),
    ] {
        for archive in [false, true] {
            let path = dir.path().join(format!("{label}-{archive}"));
            fs::create_dir(&path).unwrap();
            let open = |path: &Path, archive| {
                MultiStorage::open(path, 16, kind, archive, false, false).unwrap()
            };
            {
                let store = open(&path, archive);
                let db = store.db_at(BlockId::latest()).unwrap().unwrap();
                StateDBWrapper(db)
                    .update_block(
                        block.clone(),
                        BlockStorageDiff {
                            new_accounts: vec![NewAccount {
                                address: slot,
                                balance: U256::ZERO,
                                nonce: 1,
                                code_hash: keccak256([0xef]),
                            }],
                            ..Default::default()
                        },
                    )
                    .unwrap();
            }
            let seed = || {
                Command::new(env!("CARGO_BIN_EXE_leafage-evm"))
                    .arg("tempo-seed")
                    .arg("--db-path")
                    .arg(&path)
                    .arg("--manifest")
                    .arg(&manifest)
                    .args(["--db-type", label])
                    .output()
                    .unwrap()
            };
            if !archive {
                write_manifest(BTreeMap::new());
                let first = seed();
                assert!(
                    first.status.success(),
                    "{}",
                    String::from_utf8_lossy(&first.stderr)
                );
            }
            write_manifest(BTreeMap::from([(slot, B256::with_last_byte(7))]));
            for _ in 0..2 {
                let out = seed();
                let stderr = String::from_utf8_lossy(&out.stderr);
                if archive {
                    assert!(
                        !out.status.success(),
                        "{label} archive accepted as snapshot"
                    );
                    assert!(stderr.contains("snapshot"), "{stderr}");
                } else {
                    assert!(out.status.success(), "{stderr}");
                }
            }
            let expected = if archive { U256::ZERO } else { U256::from(7) };
            {
                let store = open(&path, archive);
                let db = store.db_at(BlockId::latest()).unwrap().unwrap();
                assert_eq!(db.read_latest_block_hash().unwrap(), block.hash());
                assert_eq!(db.read_storage(NAMESPACE, slot).unwrap(), expected);
                assert_eq!(db.projection_slots().unwrap().len(), usize::from(!archive));
                assert_eq!(
                    db.read_account(slot).unwrap().unwrap().code_hash,
                    keccak256([0xef])
                );
            }
            // An erroneous snapshot write into an archive would be invisible to a
            // versioned point lookup. Check the unversioned key as well.
            let store = open(&path, false);
            let db = store.db_at(BlockId::latest()).unwrap().unwrap();
            assert_eq!(db.read_storage(NAMESPACE, slot).unwrap(), expected);
        }
    }
}
