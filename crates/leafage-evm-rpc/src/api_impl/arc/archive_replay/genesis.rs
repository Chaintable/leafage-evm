//! Arc mainnet genesis keys from arc-node 830ad37 assets/mainnet/genesis.json.
//! Account values, code and storage are read by the shared genesis builder.

use crate::pipeline::genesis::GenesisOptions;
use alloy::primitives::{Address, B256};
use std::{collections::BTreeMap, sync::LazyLock};

static ALLOC: LazyLock<BTreeMap<Address, Vec<B256>>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("mainnet_genesis_keys.json"))
        .expect("valid pinned Arc genesis keys")
});

/// The accounts of the alloc, whose storage keys and code the Writer lists in full.
pub(crate) fn alloc() -> (Vec<Address>, GenesisOptions<'static>) {
    let options = GenesisOptions {
        storage_keys: Some(&ALLOC),
        strict: true,
        deduplicate_code: false,
    };
    (ALLOC.keys().copied().collect(), options)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::chain::ReplayOptions;
    use crate::pipeline::genesis::{genesis_output, GenesisState};
    use crate::pipeline::replay::tests::Accounts;
    use alloy::{primitives::U256, rpc::types::Block};
    use evm2::AccountInfo;

    #[test]
    fn no_traces_preserves_genesis_transactions_and_storage_diff() {
        let mut db = Accounts::default();
        for address in ALLOC.keys() {
            db.0.insert(
                *address,
                AccountInfo {
                    balance: U256::from(1),
                    ..Default::default()
                },
            );
        }
        let block = Block::default();
        let mut options = ReplayOptions {
            strict: true,
            check_state: false,
            state_diff: true,
            traces: true,
        };
        let output = |options| {
            let (addresses, genesis) = alloc();
            genesis_output(&addresses, &GenesisState(&db), &block, options, genesis).unwrap()
        };
        let traced = output(options);
        options.traces = false;
        let plain = output(options);
        assert!(!traced.block_file.traces.is_empty());
        assert!(!traced.block_file.storage_contracts.is_empty());
        assert!(plain.block_file.traces.is_empty());
        assert!(plain.block_file.storage_contracts.is_empty());
        assert_eq!(plain.block_file.txs.len(), ALLOC.len() + 1);
        assert_eq!(
            serde_json::to_value(plain.block_file.txs).unwrap(),
            serde_json::to_value(traced.block_file.txs).unwrap()
        );
        assert_eq!(plain.state_diff, traced.state_diff);
    }
}
