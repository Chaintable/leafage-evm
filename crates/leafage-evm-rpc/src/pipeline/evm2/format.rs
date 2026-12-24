//! How a go-ethereum Writer writes a block down.

use super::convert::append_tx_traces;
use super::inspector::PipelineInspector;
use crate::pipeline::chain::StorageSlots;
use crate::pipeline::replay::OutputFormat;
use crate::pipeline::types::{BlockFile, PipelineTransaction};
use alloy::consensus::TxEnvelope;
use alloy::primitives::{keccak256, Address, B256, KECCAK256_EMPTY, U256};
use anyhow::{Context as _, Result};
use evm2::block::bundle_state::{BundleAccount, BundleState};
use evm2::{EvmTypes, TxResult};
use leafage_evm_types::{
    AccountStorageDiff, BlockStorageDiff, IndexValuePair, NewAccount, NewCode,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Default)]
pub(crate) struct GethFormat {
    /// Block-wide index of the next successful log.
    log_index: u64,
    storage_contracts: BTreeSet<Address>,
}

impl<T: EvmTypes> OutputFormat<T> for GethFormat {
    type Inspector = PipelineInspector;

    fn inspector(&self) -> PipelineInspector {
        PipelineInspector::new()
    }

    fn add_transaction(
        &mut self,
        file: &mut BlockFile,
        mut tx: PipelineTransaction,
        envelope: &TxEnvelope,
        _result: &TxResult<T>,
        inspector: Option<PipelineInspector>,
    ) -> Result<()> {
        if let Some(inspector) = inspector {
            // geth fails a creation that could not pay for its code (before
            // Homestead), although the contract stays, without code.
            tx.status &= !inspector.code_deposit_failed();
            let (arena, sstore) = inspector.into_traces();
            append_tx_traces(
                envelope.tx_hash(),
                &arena,
                &sstore,
                &mut self.log_index,
                &mut self.storage_contracts,
                file,
            );
        }
        file.txs.push(tx);
        Ok(())
    }

    fn storage_contracts(&self, _changes: &BundleState) -> Vec<Address> {
        self.storage_contracts.iter().copied().collect()
    }

    /// Net changes: an account is listed only when its balance, nonce or code
    /// changed, a slot only when its final value differs from the one before
    /// the block.
    fn state_diff(
        &self,
        changes: BundleState,
        parent: &dyn StorageSlots,
    ) -> Result<BlockStorageDiff> {
        let mut new_accounts = BTreeMap::new();
        let mut deleted_accounts = BTreeSet::new();
        let mut storage_diffs = BTreeMap::new();
        let mut new_codes = BTreeMap::new();
        for (address, account) in &changes.state {
            let hashed = keccak256(address);
            let before = account.original_info.as_ref();
            // A destroyed account's slots set before the block are zero now,
            // also when it is created again, like geth lists them: a reader
            // of the diff that does not clear the storage of deleted
            // accounts would keep them otherwise, and a contract created
            // again within the block is not listed as deleted at all.
            let slots_before = if account.was_destroyed() && before.is_some() {
                let slots = parent.storage_slots(*address)?.with_context(|| {
                    format!("the archive cannot list the storage of destroyed account {address}")
                })?;
                Some(slots.into_iter().collect())
            } else {
                None
            };
            let diffs = storage_diff(account, slots_before);
            if !diffs.is_empty() {
                storage_diffs.insert(
                    hashed,
                    AccountStorageDiff {
                        address: hashed,
                        diffs,
                    },
                );
            }
            let Some(info) = &account.info else {
                if before.is_some() {
                    deleted_accounts.insert(hashed);
                }
                continue;
            };
            let unchanged = before.is_some_and(|before| {
                before.balance == info.balance
                    && before.nonce == info.nonce
                    && before.code_hash == info.code_hash
            });
            if !unchanged {
                new_accounts.insert(
                    hashed,
                    NewAccount {
                        address: hashed,
                        balance: info.balance,
                        nonce: info.nonce,
                        code_hash: info.code_hash,
                    },
                );
            }
            let code_hash = info.code_hash;
            if code_hash != KECCAK256_EMPTY
                && before.map(|before| before.code_hash) != Some(code_hash)
            {
                let code = changes
                    .contracts
                    .get(&code_hash)
                    .with_context(|| format!("no code for {address}, code hash {code_hash}"))?
                    .original_bytes();
                new_codes.insert(code_hash, NewCode { code_hash, code });
            }
        }
        Ok(BlockStorageDiff {
            hash: B256::ZERO,
            parent_hash: B256::ZERO,
            new_accounts: new_accounts.into_values().collect(),
            deleted_accounts: deleted_accounts.into_iter().collect(),
            storage_diffs: storage_diffs.into_values().collect(),
            new_codes: new_codes.into_values().collect(),
        })
    }
}

/// The slots of `account` whose value differs from the one before the block.
/// `before`, the account's non-zero slots (hashed keys) before the block, is
/// given for an account the block destroyed: its changes only hold what was
/// written after the destruction, on cleared storage.
fn storage_diff(
    account: &BundleAccount,
    before: Option<HashMap<B256, U256>>,
) -> Vec<IndexValuePair> {
    let destroyed = before.is_some();
    let mut before = before.unwrap_or_default();
    let mut diffs = Vec::new();
    for (key, slot) in &account.storage {
        let index = keccak256(key.to_be_bytes::<32>());
        let original = if destroyed {
            before.remove(&index).unwrap_or_default()
        } else {
            slot.original_value()
        };
        let value = slot.present_value();
        if value != original {
            diffs.push(IndexValuePair { index, value });
        }
    }
    diffs.extend(before.into_keys().map(|index| IndexValuePair {
        index,
        value: U256::ZERO,
    }));
    diffs.sort_by_key(|pair| pair.index);
    diffs
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::block::bundle_state::{AccountStatus, StorageSlot};
    use evm2::bytecode::Bytecode;
    use evm2::{AccountInfo, BaseEvmTypes};

    const CONTRACT: Address = Address::with_last_byte(9);

    /// A parent state holding `slots` (index, value) in every account, or one
    /// that cannot list them.
    struct Slots(Option<Vec<(u64, u64)>>);

    impl StorageSlots for Slots {
        fn storage_slots(&self, _: Address) -> Result<Option<Vec<(B256, U256)>>> {
            Ok(self.0.as_ref().map(|slots| {
                slots
                    .iter()
                    .map(|(slot, value)| (pair(*slot, 0).index, U256::from(*value)))
                    .collect()
            }))
        }
    }

    fn pair(slot: u64, value: u64) -> IndexValuePair {
        IndexValuePair {
            index: keccak256(U256::from(slot).to_be_bytes::<32>()),
            value: U256::from(value),
        }
    }

    fn sorted(mut pairs: Vec<IndexValuePair>) -> Vec<IndexValuePair> {
        pairs.sort_by_key(|pair| pair.index);
        pairs
    }

    fn info(nonce: u64) -> AccountInfo {
        AccountInfo {
            nonce,
            ..AccountInfo::empty()
        }
    }

    /// The diff of a block that takes [`CONTRACT`] from `before` to `after`,
    /// writing the slots `(slot, from, to)`.
    fn diff(
        before: Option<AccountInfo>,
        after: Option<AccountInfo>,
        status: AccountStatus,
        slots: &[(u64, u64, u64)],
        parent: Option<Vec<(u64, u64)>>,
    ) -> Result<BlockStorageDiff> {
        let storage = slots
            .iter()
            .map(|(slot, from, to)| {
                let value = StorageSlot::new_changed(U256::from(*from), U256::from(*to));
                (U256::from(*slot), value)
            })
            .collect();
        let mut changes = BundleState::default();
        let account = BundleAccount::new(before, after, storage, status);
        changes.state.insert(CONTRACT, account);
        OutputFormat::<BaseEvmTypes>::state_diff(&GethFormat::default(), changes, &Slots(parent))
    }

    #[test]
    fn destroyed_account_lists_its_set_slots_as_zero() {
        let parent = || Some(vec![(1, 7), (5, 8)]);
        let gone = diff(Some(info(1)), None, AccountStatus::Destroyed, &[], parent()).unwrap();
        assert_eq!(gone.deleted_accounts, vec![keccak256(CONTRACT)]);
        assert!(gone.new_accounts.is_empty());
        assert_eq!(
            gone.storage_diffs[0].diffs,
            sorted(vec![pair(1, 0), pair(5, 0)])
        );

        // Created again: not deleted, and still loses slot 1. Slot 5 is set
        // to its old value, so it did not change.
        let again = diff(
            Some(info(1)),
            Some(info(1)),
            AccountStatus::DestroyedChanged,
            &[(2, 0, 4), (5, 0, 8)],
            parent(),
        )
        .unwrap();
        assert!(again.deleted_accounts.is_empty());
        assert!(again.new_accounts.is_empty());
        assert_eq!(
            again.storage_diffs[0].diffs,
            sorted(vec![pair(1, 0), pair(2, 4)])
        );
    }

    #[test]
    fn destroyed_account_needs_its_storage_listed() {
        let destroyed = AccountStatus::Destroyed;
        assert!(diff(Some(info(1)), None, destroyed, &[], None).is_err());
        // One the block created had no storage before, and leaves no trace.
        let diff = diff(None, None, destroyed, &[], None).unwrap();
        assert!(diff.deleted_accounts.is_empty() && diff.storage_diffs.is_empty());
    }

    #[test]
    fn only_net_changes_are_listed() {
        let changed = AccountStatus::Changed;
        let slots = [(1, 7, 7), (2, 7, 0)];
        let diff = diff(Some(info(1)), Some(info(1)), changed, &slots, None).unwrap();
        assert!(diff.new_accounts.is_empty() && diff.new_codes.is_empty());
        assert_eq!(diff.storage_diffs[0].diffs, vec![pair(2, 0)]);
    }

    #[test]
    fn deployed_code_is_listed_once_changed() {
        let code = Bytecode::new_raw(vec![0x00].into());
        let code_hash = code.hash_slow();
        let deployed = AccountInfo {
            code_hash,
            ..info(1)
        };
        let format = GethFormat::default();
        let run = |before: Option<AccountInfo>, contracts: &[Bytecode]| {
            let mut changes = BundleState::default();
            let account = BundleAccount::new(
                before,
                Some(deployed.clone()),
                Default::default(),
                AccountStatus::Changed,
            );
            changes.state.insert(CONTRACT, account);
            for code in contracts {
                changes.contracts.insert(code.hash_slow(), code.clone());
            }
            OutputFormat::<BaseEvmTypes>::state_diff(&format, changes, &Slots(None))
        };
        let diff = run(Some(info(0)), &[code]).unwrap();
        assert_eq!(diff.new_codes.len(), 1);
        assert_eq!(diff.new_codes[0].code.as_ref(), &[0x00]);
        assert!(run(Some(deployed.clone()), &[])
            .unwrap()
            .new_codes
            .is_empty());
        assert!(run(Some(info(0)), &[]).is_err());
    }
}
