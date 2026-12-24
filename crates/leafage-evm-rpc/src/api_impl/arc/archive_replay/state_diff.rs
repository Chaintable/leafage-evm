// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Writer BundleState extraction, ported from arc-node 830ad37 debank_trace.rs.
use alloy::primitives::{keccak256, Address, Bytes, B256 as H256, KECCAK256_EMPTY, U256};
use anyhow::Context;
use evm2::block::bundle_state::{BundleAccount, BundleState, StorageSlot};
use leafage_evm_types::{
    AccountStorageDiff, BlockStorageDiff, IndexValuePair, NewAccount, NewCode,
};

/// The slots of `account` that the Writer lists. Once an account was destroyed in the block, evm2
/// keeps a slot that was zero before the block and is zero again; the Writer drops it.
fn written_slots(account: &BundleAccount) -> impl Iterator<Item = (&U256, &StorageSlot)> {
    (account.storage.iter())
        .filter(|(_, slot)| !(slot.original_value().is_zero() && slot.present_value().is_zero()))
}

pub fn get_storage_contracts_from_bundle(bundle: &BundleState) -> Vec<Address> {
    let mut storage_contracts: Vec<_> = bundle
        .state
        .iter()
        .filter(|(_, account)| written_slots(account).next().is_some())
        .map(|(address, _)| *address)
        .collect();
    storage_contracts.sort_unstable();
    storage_contracts
}

pub fn get_storage_diffs_from_bundle(bundle: BundleState) -> anyhow::Result<BlockStorageDiff> {
    let mut new_accounts = Vec::new();
    let mut deleted_accounts = Vec::new();
    let mut storage_diffs = Vec::new();
    let mut new_codes = Vec::new();
    let contracts = bundle.contracts;

    for (address, account) in bundle.state {
        let Some(info) = &account.info else {
            deleted_accounts.push(keccak256(address.0));
            continue;
        };

        new_accounts.push(NewAccount {
            address: keccak256(address.0),
            balance: info.balance,
            nonce: info.nonce,
            code_hash: info.code_hash,
        });

        let diffs: Vec<IndexValuePair> = written_slots(&account)
            .map(|(key, slot)| IndexValuePair {
                index: keccak256::<[u8; 32]>(key.to_be_bytes()),
                value: slot.present_value(),
            })
            .collect();
        if !diffs.is_empty() {
            storage_diffs.push(AccountStorageDiff {
                address: keccak256(address.0),
                diffs,
            });
        }

        let code_hash = info.code_hash;
        if account
            .original_info
            .as_ref()
            .is_some_and(|old| old.code_hash == code_hash)
        {
            continue;
        }
        // The Writer lists the empty code of a new account too.
        let code = if code_hash == KECCAK256_EMPTY {
            Bytes::new()
        } else {
            contracts
                .get(&code_hash)
                .with_context(|| format!("no code for {address}, code hash {code_hash}"))?
                .original_bytes()
        };
        new_codes.push(NewCode { code_hash, code });
    }

    let mut state_diff = BlockStorageDiff {
        hash: H256::ZERO,
        parent_hash: H256::ZERO,
        new_accounts,
        deleted_accounts,
        storage_diffs,
        new_codes,
    };
    sort_block_storage_diff(&mut state_diff);
    Ok(state_diff)
}

fn sort_block_storage_diff(state_diff: &mut BlockStorageDiff) {
    state_diff
        .new_accounts
        .sort_unstable_by_key(|account| account.address);
    state_diff.deleted_accounts.sort_unstable();
    for account in &mut state_diff.storage_diffs {
        account.diffs.sort_unstable_by_key(|diff| diff.index);
    }
    state_diff
        .storage_diffs
        .sort_unstable_by_key(|account| account.address);
    state_diff
        .new_codes
        .sort_unstable_by_key(|code| code.code_hash);
}
