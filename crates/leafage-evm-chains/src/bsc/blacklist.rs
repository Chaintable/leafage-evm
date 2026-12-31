use alloy::{
    consensus::{Transaction, TxEip7702},
    primitives::{address, U256},
};
use evm2::ethereum::LazyTxEip7702;
use leafage_evm_types::Address;
use std::{collections::HashSet, sync::LazyLock};

/// Global static blacklist for BSC Nano addresses that are not allowed to participate
pub static NANO_BLACKLIST: LazyLock<HashSet<Address>> = LazyLock::new(|| {
    let blacklisted_addresses = vec![
        address!("0x489A8756C18C0b8B24EC2a2b9FF3D4d447F79BEc"),
        address!("0xFd6042Df3D74ce9959922FeC559d7995F3933c55"),
        // Test Account
        address!("0xdb789Eb5BDb4E559beD199B8b82dED94e1d056C9"),
    ];
    blacklisted_addresses.into_iter().collect()
});

/// Checks if an address is blacklisted
pub fn is_blacklisted(address: &Address) -> bool {
    NANO_BLACKLIST.contains(address)
}

/// `tx` with its authorities recovered, so that execution skips the authorizations a blacklisted
/// address signed, as it skips the ones without a valid signature.
/// https://github.com/bnb-chain/bsc/blob/develop/core/state_transition.go#L593
///
/// Recovery is expensive: call this only once the transaction has paid for its authorizations.
/// The ones execution skips for their chain id or nonce are not recovered.
pub fn skip_blacklisted_authorities(tx: &LazyTxEip7702, chain_id: u64) -> LazyTxEip7702 {
    let authorities = tx
        .authorizations()
        .map(|authorization| {
            let auth_chain_id = authorization.chain_id();
            if !auth_chain_id.is_zero() && *auth_chain_id != U256::from(chain_id)
                || authorization.nonce() == u64::MAX
            {
                return None;
            }
            authorization
                .authority()
                .filter(|authority| !is_blacklisted(authority))
        })
        .collect();
    LazyTxEip7702::from_cached_recovered_authorizations(
        TxEip7702 {
            chain_id: tx.chain_id,
            nonce: tx.nonce,
            gas_limit: tx.gas_limit,
            max_fee_per_gas: tx.max_fee_per_gas,
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
            to: tx.to,
            value: tx.value,
            access_list: tx.access_list.clone(),
            authorization_list: tx.authorization_list().unwrap_or_default().to_vec(),
            input: tx.input.clone(),
        },
        authorities,
    )
}
