//! T14 account configuration commitments.
//!
//! Natively the commitment is an account field. Here it is journaled storage of the
//! ConfigurableAccount precompile, one slot per account, so frame reverts, failed
//! batches, committed simulations and discarded calls follow the revm journal.
//!
//! The writer stores each commitment under `(NAMESPACE, keccak256(account))`. A
//! storage miss for a slot read here is resolved by [`projected_key`] in the state
//! layer below the EVM cache.
use alloy::primitives::{b256, keccak256, Address, B256, U256};
use alloy_evm::{EvmInternals, EvmInternalsError};
use std::cell::Cell;
use tempo_contracts::precompiles::CONFIGURABLE_ACCOUNT_ADDRESS as ADDRESS;

/// `keccak256("chaintable/tempo/config-commitment/v1")`, the writer's hashed address key.
pub const NAMESPACE: B256 =
    b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");

/// `keccak256(ADDRESS)`, the state key of the journaled slots.
const ADDRESS_HASH: B256 =
    b256!("d3017210602a32aba7276b661d409944b5fa8fd5f917bcb2a3e1f39b439e415e");

thread_local! {
    /// The account whose slot is being loaded. The state layer cannot invert the
    /// slot hash, and the load runs synchronously on this thread.
    static LOADING: Cell<Option<Address>> = const { Cell::new(None) };
}

/// The journaled slot holding `account`'s commitment.
pub fn slot(account: Address) -> U256 {
    U256::from_be_slice(account.as_slice())
}

pub fn read(internals: &mut EvmInternals<'_>, account: Address) -> Result<B256, EvmInternalsError> {
    access(internals, account, |internals| {
        Ok(internals.sload(ADDRESS, slot(account))?.data.into())
    })
}

pub fn write(
    internals: &mut EvmInternals<'_>,
    account: Address,
    value: B256,
) -> Result<(), EvmInternalsError> {
    access(internals, account, |internals| {
        // A touched account is committed with its storage.
        internals.touch_account(ADDRESS)?;
        internals.sstore(ADDRESS, slot(account), value.into())?;
        Ok(())
    })
}

/// Runs `f` with `account`'s slot loadable. Natively the commitment is an account
/// field, so the access leaves the precompile account cold if it was.
fn access<T>(
    internals: &mut EvmInternals<'_>,
    account: Address,
    f: impl FnOnce(&mut EvmInternals<'_>) -> Result<T, EvmInternalsError>,
) -> Result<T, EvmInternalsError> {
    let was_cold = internals.load_account_mut(ADDRESS)?.is_cold;
    let result = {
        let _loading = Loading::new(account);
        f(internals)
    };
    if was_cold {
        internals.load_account_mut(ADDRESS)?.data.unsafe_mark_cold();
    }
    result
}

struct Loading;

impl Loading {
    fn new(account: Address) -> Self {
        LOADING.set(Some(account));
        Self
    }
}

impl Drop for Loading {
    fn drop(&mut self) {
        LOADING.set(None);
    }
}

/// The writer's slot key for a state read of `(address_hash, _)` issued by [`read`].
pub fn projected_key(address_hash: B256) -> Option<B256> {
    if address_hash != ADDRESS_HASH {
        return None;
    }
    LOADING.get().map(keccak256)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_their_preimages() {
        assert_eq!(
            NAMESPACE,
            keccak256("chaintable/tempo/config-commitment/v1")
        );
        assert_eq!(ADDRESS_HASH, keccak256(ADDRESS));
    }
}
