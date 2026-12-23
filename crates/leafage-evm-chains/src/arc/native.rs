use alloy::{
    primitives::{b256, keccak256, Address, Log, B256, U256},
    sol,
    sol_types::SolEvent,
};
use evm2::{
    evm::{DbResult, SYSTEM_ADDRESS},
    Evm,
};

use super::ArcEvmTypes;
use crate::arc::{ArcHardfork, ArcHardforkFlags};

// Single source shared with the precompiles, so EVM-level checks cannot drift from them.
pub(crate) use super::precompile::{
    revert_message_to_bytes as revert_message, ERR_BLOCKED_ADDRESS,
    ERR_SELFDESTRUCTED_BALANCE_INCREASED, ERR_ZERO_ADDRESS, NATIVE_COIN_CONTROL_ADDRESS,
};

/// Solidity mapping slot for `NativeCoinControl.isBlocklisted`.
const BLOCKLIST_MAPPING_SLOT: B256 =
    b256!("0000000000000000000000000000000000000000000000000000000000000002");

sol! {
    #[derive(Debug, PartialEq, Eq)]
    event Transfer(address indexed from, address indexed to, uint256 amount);
}

#[inline]
pub fn blocklist_storage_slot(address: Address) -> U256 {
    let mut input = [0u8; 64];
    input[12..32].copy_from_slice(address.as_slice());
    input[32..].copy_from_slice(BLOCKLIST_MAPPING_SLOT.as_slice());
    U256::from_be_bytes(keccak256(input).0)
}

/// Any non-zero mapping value denotes a blocklisted address.
#[inline]
pub fn is_blocklisted_status(status: U256) -> bool {
    !status.is_zero()
}

/// The log of a SELFDESTRUCT before Zero5; from Zero5 on evm2 emits transfer logs (EIP-7708).
pub(crate) fn eip7708_transfer_log(from: Address, to: Address, amount: U256) -> Log {
    Log {
        address: SYSTEM_ADDRESS,
        data: Transfer { from, to, amount }.encode_log_data(),
    }
}

/// Reads the blocklist without charging gas. The slot read becomes warm.
pub(crate) fn is_address_blocklisted(
    evm: &mut Evm<'_, ArcEvmTypes>,
    address: Address,
) -> DbResult<bool> {
    let mut slot = evm.state_mut().storage_slot(
        &NATIVE_COIN_CONTROL_ADDRESS,
        blocklist_storage_slot(address),
    )?;
    slot.warm();
    Ok(is_blocklisted_status(slot.current()))
}

/// Why Arc refuses a transfer of `amount` from `from` to `to`, or `None` if it may proceed.
pub(crate) fn transfer_refusal(
    evm: &mut Evm<'_, ArcEvmTypes>,
    from: Address,
    to: Address,
    amount: U256,
) -> DbResult<Option<&'static str>> {
    if amount.is_zero() {
        return Ok(None);
    }

    let flags: ArcHardforkFlags = evm.config_spec_id();
    if flags.is_active(ArcHardfork::Zero5) && (from.is_zero() || to.is_zero()) {
        return Ok(Some(ERR_ZERO_ADDRESS));
    }
    if is_address_blocklisted(evm, from)? || is_address_blocklisted(evm, to)? {
        return Ok(Some(ERR_BLOCKED_ADDRESS));
    }
    if flags.is_active(ArcHardfork::Zero5) {
        let mut target = evm.state_mut().account(&to)?;
        // Zero7 makes this an observation-only probe. The target must not remain
        // warm merely because Arc checked whether it was already selfdestructed.
        if !flags.is_active(ArcHardfork::Zero7) {
            target.warm();
        }
        if target.is_destructed() {
            return Ok(Some(ERR_SELFDESTRUCTED_BALANCE_INCREASED));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{address, b256};

    #[test]
    fn blocklist_slot_matches_arc_contract_layout() {
        let account = address!("D308a07F97db36C338e8FE2AfB09267781d00811");
        let expected = b256!("c0814ebfa96e99aee5c17f259ae3205e7b664343916807a4a968c9f94e32f89b");

        assert_eq!(
            blocklist_storage_slot(account),
            U256::from_be_bytes(expected.0)
        );
        assert!(!is_blocklisted_status(U256::ZERO));
        assert!(is_blocklisted_status(U256::MAX));
    }

    #[test]
    fn eip7708_log_uses_system_emitter_and_erc20_layout() {
        let from = Address::with_last_byte(1);
        let to = Address::with_last_byte(2);
        let amount = U256::from(3);
        let log = eip7708_transfer_log(from, to, amount);

        assert_eq!(
            log.address,
            address!("fffffffffffffffffffffffffffffffffffffffe")
        );
        assert_eq!(
            log.data.topics(),
            &[
                b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"),
                B256::left_padding_from(from.as_slice()),
                B256::left_padding_from(to.as_slice()),
            ]
        );
        assert_eq!(log.data.data.as_ref(), &amount.to_be_bytes::<32>());
    }

    #[test]
    fn revert_message_is_solidity_error_string() {
        let encoded = revert_message(ERR_BLOCKED_ADDRESS);

        assert_eq!(&encoded[..4], &[0x08, 0xc3, 0x79, 0xa0]);
        assert!(encoded.len() >= 4 + 32 + 32 + ERR_BLOCKED_ADDRESS.len());
    }
}
