//! The writer stores commitments as ordinary storage rows under a reserved namespace.
use alloy::primitives::{b256, keccak256, Address, B256};
use anyhow::{ensure, Context, Result};
use leafage_evm_storage::StateDB;

pub(super) const NAMESPACE: B256 =
    b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");
const COLLISION: &str = "TEMPO_PROJECTION_NAMESPACE_COLLISION";

pub(super) fn check_public_address(account: Address) -> Result<()> {
    ensure!(keccak256(account) != NAMESPACE, "{COLLISION}");
    Ok(())
}

pub(super) fn read_account(state: &impl StateDB, account: Address) -> Result<B256> {
    check_public_address(account)?;
    let io_error = "TEMPO_PROJECTION_DATA_UNAVAILABLE";
    ensure!(
        state.basic(NAMESPACE).context(io_error)?.is_none(),
        "{COLLISION}"
    );
    let word = state
        .storage(NAMESPACE, keccak256(account))
        .context(io_error)?;
    Ok(B256::from(word.to_be_bytes::<32>()))
}
