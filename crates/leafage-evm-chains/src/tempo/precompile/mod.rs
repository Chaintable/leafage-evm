//! Tempo precompile implementations for leafage-evm.
//!
//! This module provides the storage infrastructure, error handling, and
//! trait definitions required by all 9 Tempo precompile contracts.
//!
//! ## Architecture
//!
//! - [`error`] -- `TempoPrecompileError`, `Result<T>`, `IntoPrecompileResult`
//! - [`storage`] -- `PrecompileStorageProvider` trait, `LeafageStorageProvider`, `StorageCtx`
//! - [`storage_types`] -- `Slot`, `Mapping`, packing helpers, primitive type encoders

pub mod account_keychain;
pub mod address_registry;
pub mod configurable_account;
pub mod current_committee;
pub mod error;
pub mod fee_manager;
pub mod nonce;
pub mod receive_policy_guard;
pub mod signature_verifier;
pub mod stablecoin_dex;
pub mod storage;
pub mod storage_credits;
pub mod storage_types;
pub mod tip20;
pub mod tip20_channel_reserve;
pub mod tip20_factory;
pub mod tip403_registry;
pub mod validator_config;
pub mod validator_config_v2;
pub mod zone_factory;

#[cfg(test)]
pub(crate) mod test_utils;
#[cfg(test)]
mod event_abi_tests;
#[cfg(test)]
mod official_abi_tests;

pub use error::{IntoPrecompileResult, Result, TempoPrecompileError};
pub use storage::{
    CheckpointGuard, ContractStorage, LeafageStorageProvider, PrecompileStorageProvider,
    StorageCtx, StorageOps,
};
pub use storage_types::{
    packing, packing::FieldLocation, BytesLikeHandler, FromWord, Handler, Layout, LayoutCtx,
    Mapping, Packable, Slot, Storable, StorableType, StorageKey,
};

use alloy::primitives::{Address, Bytes};
use alloy::sol_types::{SolCall, SolError};
use evm2::precompiles::{PrecompileError, PrecompileHalt, PrecompileResult};

// Official address/error definitions only; activation and dispatch remain local.
pub use tempo_contracts::precompiles::{
    UnknownFunctionSelector, ACCOUNT_KEYCHAIN_ADDRESS, ADDRESS_REGISTRY_ADDRESS,
    CONFIGURABLE_ACCOUNT_ADDRESS, CURRENT_COMMITTEE_ADDRESS, DEFAULT_FEE_TOKEN,
    INITIAL_FACTORY_OWNER as INITIAL_ZONE_FACTORY_OWNER, NONCE_PRECOMPILE_ADDRESS,
    PATH_USD_ADDRESS, RECEIVE_POLICY_GUARD_ADDRESS, SIGNATURE_VERIFIER_ADDRESS,
    STABLECOIN_DEX_ADDRESS, STORAGE_CREDITS_ADDRESS, TIP20_CHANNEL_RESERVE_ADDRESS,
    TIP20_FACTORY_ADDRESS, TIP403_REGISTRY_ADDRESS, TIP_FEE_MANAGER_ADDRESS,
    VALIDATOR_CONFIG_ADDRESS, VALIDATOR_CONFIG_V2_ADDRESS, ZONE_FACTORY_ADDRESS,
    ZONE_MESSENGER_ADDRESS, ZONE_PORTAL_IMPL_ADDRESS, ZONE_VERIFIER_ADDRESS,
};

// ===========================================================================
// Gas constants
// ===========================================================================

/// Input per word cost before T11. Covers ABI decoding and cloning of input into call data.
const PRE_T11_INPUT_PER_WORD_COST: u64 = 6;

/// Input per word cost starting at T11 (TIP-1100).
const POST_T11_INPUT_PER_WORD_COST: u64 = 30;

/// Gas cost for `ecrecover` signature verification.
pub const ECRECOVER_GAS: u64 = 3_000;

/// Maximum allocation allowed while ABI-decoding one precompile call.
/// Matches Tempo v1.13.1 and prevents crafted dynamic offsets/lengths from
/// forcing unbounded allocations during `eth_call` and trace simulation.
pub const ABI_DECODER_MEMORY_LIMIT: usize = 16 * 1024 * 1024;

#[inline]
pub const fn abi_decoder_config(
    spec: crate::tempo::hardfork::TempoHardfork,
) -> alloy::sol_types::abi::AbiDecoderConfig {
    alloy::sol_types::abi::AbiDecoderConfig::new()
        .memory_limit(ABI_DECODER_MEMORY_LIMIT)
        .strict(spec.is_t11())
}

/// Decodes precompile calldata under the fork's ABI rules.
///
/// TIP-1116 (T12) accepts trailing bytes after an otherwise strict encoding. alloy 1.7.2
/// cannot skip only strict mode's final length check, so the input is decoded strictly again
/// up to its canonical length: a strict encoding is the canonical one, which ends at
/// `4 + abi_encoded_size()`.
pub fn decode_precompile_call<C: alloy::sol_types::SolInterface>(
    calldata: &[u8],
    spec: crate::tempo::hardfork::TempoHardfork,
) -> core::result::Result<C, alloy::sol_types::Error> {
    let config = abi_decoder_config(spec);
    let error = match C::abi_decode_with_config(calldata, config) {
        Ok(call) => return Ok(call),
        Err(error) if spec.is_t12() => error,
        Err(error) => return Err(error),
    };
    let Ok(call) = C::abi_decode_with_config(calldata, config.strict(false).validate(true)) else {
        return Err(error);
    };
    let canonical_len = 4 + call.abi_encoded_size();
    if canonical_len >= calldata.len() {
        return Err(error);
    }
    C::abi_decode_with_config(&calldata[..canonical_len], config).map_err(|_| error)
}

/// Charges duplicate validation before sorting, preserving the pre-T11 zero-cost schedule.
pub fn has_duplicates_metered<T: Ord>(
    storage: &mut StorageCtx,
    values: impl IntoIterator<Item = T>,
) -> Result<bool> {
    let mut values = values.into_iter().collect::<Vec<_>>();
    let cost = if storage.spec().is_t11() {
        u64::try_from(values.len())
            .ok()
            .and_then(|len| len.checked_mul(20))
            .ok_or(TempoPrecompileError::OutOfGas)?
    } else {
        0
    };
    storage.deduct_gas(cost)?;
    values.sort_unstable();
    Ok(values.windows(2).any(|pair| pair[0] == pair[1]))
}

/// Returns the gas cost for decoding calldata of the given length, rounded up to word boundaries.
#[inline]
pub fn input_cost(calldata_len: usize) -> u64 {
    let per_word_cost = if StorageCtx.spec().is_t11() {
        POST_T11_INPUT_PER_WORD_COST
    } else {
        PRE_T11_INPUT_PER_WORD_COST
    };

    calldata_len
        .div_ceil(32)
        .saturating_mul(per_word_cost as usize) as u64
}

// ===========================================================================
// Precompile trait
// ===========================================================================

/// Trait implemented by all Tempo precompile contract types.
///
/// Precompiles must provide a dispatcher that decodes the 4-byte function selector
/// from calldata, ABI-decodes the arguments, and routes to the corresponding method.
pub trait Precompile {
    /// Dispatches an EVM call to this precompile.
    fn call(&mut self, calldata: &[u8], msg_sender: Address) -> PrecompileResult;
}

// ===========================================================================
// Solidity error types
// ===========================================================================

alloy::sol! {
    error DelegateCallNotAllowed();
    error StaticCallNotAllowed();
}

// Re-export for use in macro
pub use alloy::sol_types::SolError as _SolError;

// ===========================================================================
// Dispatch helpers
// ===========================================================================

/// Dispatches a parameterless view call, encoding the return via `T`.
#[inline]
pub fn metadata<T: SolCall>(f: impl FnOnce() -> Result<T::Return>) -> PrecompileResult {
    f().into_precompile_result(|ret| T::abi_encode_returns(&ret).into())
}

/// Dispatches a read-only call with decoded arguments, encoding the return via `T`.
#[inline]
pub fn view<T: SolCall>(call: T, f: impl FnOnce(T) -> Result<T::Return>) -> PrecompileResult {
    f(call).into_precompile_result(|ret| T::abi_encode_returns(&ret).into())
}

/// Rejects a state-mutating call made in a static context: pre-T12 with a
/// [`StaticCallNotAllowed`] revert, from T12 with an exceptional halt
/// (writer: precompiles dispatch.rs `reject_static_call`).
#[inline]
fn reject_static_call() -> PrecompileResult {
    if !StorageCtx.spec().is_t12() {
        return Err(PrecompileError::Revert(
            StaticCallNotAllowed {}.abi_encode().into(),
        ));
    }
    Err(PrecompileHalt::Other("state change during static call".into()).into())
}

/// Dispatches a state-mutating call that returns ABI-encoded data.
///
/// Rejects static calls (see [`reject_static_call`]).
#[inline]
pub fn mutate<T: SolCall>(
    call: T,
    sender: Address,
    f: impl FnOnce(Address, T) -> Result<T::Return>,
) -> PrecompileResult {
    if StorageCtx.is_static() {
        return reject_static_call();
    }
    f(sender, call).into_precompile_result(|ret| T::abi_encode_returns(&ret).into())
}

/// Dispatches a state-mutating call that returns no data.
///
/// Rejects static calls (see [`reject_static_call`]).
#[inline]
pub fn mutate_void<T: SolCall>(
    call: T,
    sender: Address,
    f: impl FnOnce(Address, T) -> Result<()>,
) -> PrecompileResult {
    if StorageCtx.is_static() {
        return reject_static_call();
    }
    f(sender, call).into_precompile_result(|()| Bytes::new())
}

pub fn dispatch_call<T>(
    calldata: &[u8],
    valid_selector: impl FnOnce([u8; 4]) -> bool,
    decode: impl FnOnce(&[u8]) -> core::result::Result<T, alloy::sol_types::Error>,
    f: impl FnOnce(T) -> PrecompileResult,
) -> PrecompileResult {
    let storage = StorageCtx::default();

    if calldata.len() < 4 {
        if !storage.spec().is_t1() {
            return Err(PrecompileHalt::Other(
                "Invalid input: missing function selector".into(),
            )
            .into());
        }
        return Err(PrecompileError::Revert(Bytes::new()));
    }

    let selector = calldata[..4]
        .try_into()
        .expect("calldata length checked above");
    if !valid_selector(selector) {
        return unknown_selector(selector);
    }

    let result = decode(calldata);

    match result {
        Ok(call) => f(call),
        Err(alloy::sol_types::Error::UnknownSelector { selector, .. }) => {
            unknown_selector(*selector)
        }
        Err(_) => Err(PrecompileError::Revert(Bytes::new())),
    }
}

pub fn unknown_selector(selector: [u8; 4]) -> PrecompileResult {
    TempoPrecompileError::UnknownFunctionSelector(selector).into_precompile_result()
}

// ===========================================================================
// Precompile registration
// ===========================================================================

/// Runs one Tempo precompile call inside an entered [`StorageCtx`].
pub type TempoPrecompileCall = fn(Address, &[u8], Address) -> PrecompileResult;

/// Returns the Tempo precompile installed at `address` for the active hardfork.
///
/// TIP-20 tokens use prefix matching; all other precompiles use exact address
/// matching. Hardfork-gated precompiles (for example signature_verifier and
/// address_registry before T3) are absent, so their addresses behave as plain
/// accounts like on the writer.
pub fn tempo_precompile(
    address: &Address,
    spec: crate::tempo::hardfork::TempoHardfork,
) -> Option<TempoPrecompileCall> {
    if tip20::is_tip20_prefix(*address) {
        Some(|address, data, caller| {
            tip20::TIP20Token::from_address_unchecked(address).call(data, caller)
        })
    } else if *address == CONFIGURABLE_ACCOUNT_ADDRESS && spec.is_t14() {
        Some(|_, data, caller| configurable_account::ConfigurableAccount::new().call(data, caller))
    } else if *address == TIP20_FACTORY_ADDRESS {
        Some(|_, data, caller| tip20_factory::TIP20Factory::new().call(data, caller))
    } else if *address == TIP403_REGISTRY_ADDRESS {
        Some(|_, data, caller| tip403_registry::TIP403Registry::new().call(data, caller))
    } else if *address == TIP_FEE_MANAGER_ADDRESS {
        Some(|_, data, caller| fee_manager::TipFeeManager::new().call(data, caller))
    } else if *address == STABLECOIN_DEX_ADDRESS {
        Some(|_, data, caller| stablecoin_dex::StablecoinDEX::new().call(data, caller))
    } else if *address == NONCE_PRECOMPILE_ADDRESS {
        Some(|_, data, caller| nonce::NonceManager::new().call(data, caller))
    } else if *address == VALIDATOR_CONFIG_ADDRESS {
        Some(|_, data, caller| validator_config::ValidatorConfig::new().call(data, caller))
    } else if *address == ACCOUNT_KEYCHAIN_ADDRESS {
        Some(|_, data, caller| account_keychain::AccountKeychain::new().call(data, caller))
    } else if *address == VALIDATOR_CONFIG_V2_ADDRESS {
        Some(|_, data, caller| validator_config_v2::ValidatorConfigV2::new().call(data, caller))
    } else if *address == SIGNATURE_VERIFIER_ADDRESS && spec.is_t3() {
        Some(|_, data, caller| signature_verifier::SignatureVerifier::new().call(data, caller))
    } else if *address == ADDRESS_REGISTRY_ADDRESS && spec.is_t3() {
        Some(|_, data, caller| address_registry::AddressRegistry::new().call(data, caller))
    } else if *address == TIP20_CHANNEL_RESERVE_ADDRESS && spec.is_t5() {
        Some(|_, data, caller| {
            tip20_channel_reserve::TIP20ChannelReserve::new().call(data, caller)
        })
    } else if *address == RECEIVE_POLICY_GUARD_ADDRESS && spec.is_t6() {
        Some(|_, data, caller| receive_policy_guard::ReceivePolicyGuard::new().call(data, caller))
    } else if *address == STORAGE_CREDITS_ADDRESS && spec.is_t7() {
        Some(|_, data, caller| storage_credits::StorageCredits::new().call(data, caller))
    } else if *address == CURRENT_COMMITTEE_ADDRESS && spec.is_t8() {
        Some(|_, data, caller| current_committee::CurrentCommittee::new().call(data, caller))
    } else if *address == ZONE_FACTORY_ADDRESS && spec.is_t10() {
        Some(|_, data, caller| zone_factory::ZoneFactory::new().call(data, caller))
    } else {
        None
    }
}

// ===========================================================================
// caller_gas_allowance — read TIP-20 balance for estimateGas gas cap
// ===========================================================================

/// Tempo gas price scaling factor (1e12).
/// Ported from Tempo writer: `tempo_primitives::transaction::TEMPO_GAS_PRICE_SCALING_FACTOR`.
pub(crate) const TEMPO_GAS_PRICE_SCALING_FACTOR: alloy::primitives::U256 =
    alloy::primitives::uint!(1_000_000_000_000_U256);

/// Computes the maximum gas the caller can afford, based on TIP-20 fee token balance.
///
/// Ported from Tempo writer: `crates/node/src/rpc/mod.rs::caller_gas_allowance`.
///
/// # Arguments
/// - `tx` -- full transaction used for writer-equivalent fee-token inference
/// - `payer` -- address whose balance determines the gas cap (caller or sponsor)
///
/// Returns `fee_token_balance * SCALING_FACTOR / gas_price`.
/// Returns `None` if gas_price is 0 or on any storage read error.
pub fn tempo_caller_gas_allowance(
    state: impl storage::ReadOnlyState,
    tx: &crate::tempo::tx::TempoTxEnv,
    payer: alloy::primitives::Address,
    gas_price: u128,
    timestamp: u64,
    chain_id: u64,
) -> Option<u64> {
    use alloy::consensus::Transaction;
    use crate::tempo::{
        fee_token::{max_fee_in_token_units, resolve_from_storage, FeeTokenCandidates},
        hardfork::TempoHardfork,
    };

    if gas_price == 0 {
        return None;
    }

    let spec = TempoHardfork::for_chain(chain_id, timestamp);

    let candidates = FeeTokenCandidates::from_tx(tx, payer, spec);
    let max_fee = max_fee_in_token_units(tx.gas_limit(), gas_price);
    let balance = storage::with_read_only_storage_ctx(
        state,
        spec,
        chain_id,
        || -> Result<alloy::primitives::U256> {
            match resolve_from_storage(candidates, payer, spec, max_fee)? {
                Ok(fee_token) => {
                    tip20::TIP20Token::from_address_unchecked(fee_token).balances[payer].read()
                }
                // No fallback token covers the gas bound; cap it by the largest balance.
                Err(insufficient) => Ok(insufficient.available),
            }
        },
    )
    .ok()?;

    // caller_gas_allowance = balance * SCALING_FACTOR / gas_price
    Some(
        balance
            .saturating_mul(TEMPO_GAS_PRICE_SCALING_FACTOR)
            .checked_div(alloy::primitives::U256::from(gas_price))
            .unwrap_or_default()
            .saturating_to(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::precompile::test_utils::TestStorageProvider;
    use alloy::primitives::{address, U256};
    use alloy::sol_types::{SolCall, SolInterface};
    use revm::precompile::{PrecompileSpecId, Precompiles};

    alloy::sol! {
        interface ITestMemoryDispatch {
            function setValues(uint256[] values) external;
            function setPayloads(bytes first, bytes second) external;
        }
    }

    alloy::sol! {
        interface ITestTrailingDispatch {
            function noArgs() external;
            function pair(uint8 a, bool b) external;
            function mixed(bytes a, string[] b) external;
            function list(bytes[] a) external;
        }
    }

    #[test]
    fn t11_strict_abi_rejects_gaps_overlap_trailing_and_padding() {
        use crate::tempo::hardfork::TempoHardfork;
        let canonical = ITestMemoryDispatch::setPayloadsCall {
            first: Bytes::from_static(&[1]),
            second: Bytes::from_static(&[2]),
        }
        .abi_encode();
        let mut trailing = canonical.clone();
        trailing.extend([0; 32]);
        let mut overlap = canonical.clone();
        overlap[36..68].copy_from_slice(&U256::from(64).to_be_bytes::<32>());
        let mut padding = canonical.clone();
        *padding.last_mut().unwrap() = 1;
        let mut gap = canonical.clone();
        gap.splice(68..68, [0; 32]);
        gap[4..36].copy_from_slice(&U256::from(96).to_be_bytes::<32>());
        gap[36..68].copy_from_slice(&U256::from(160).to_be_bytes::<32>());

        for spec in [TempoHardfork::T10, TempoHardfork::T11] {
            assert!(
                ITestMemoryDispatch::ITestMemoryDispatchCalls::abi_decode_with_config(
                    &canonical,
                    abi_decoder_config(spec),
                )
                .is_ok()
            );
            for input in [&trailing, &overlap, &padding, &gap] {
                let result = ITestMemoryDispatch::ITestMemoryDispatchCalls::abi_decode_with_config(
                    input,
                    abi_decoder_config(spec),
                );
                assert_eq!(result.is_err(), spec.is_t11(), "{spec:?}");
            }
        }
    }

    // Mirrors tempo dispatch.rs `trailing_bytes_are_allowed_from_t12`.
    #[test]
    fn trailing_bytes_are_allowed_from_t12() {
        use crate::tempo::hardfork::TempoHardfork;
        type Calls = ITestMemoryDispatch::ITestMemoryDispatchCalls;
        let call = ITestMemoryDispatch::setValuesCall {
            values: vec![U256::from(1), U256::from(2)],
        };
        let canonical = call.abi_encode();
        let mut gapped = canonical.clone();
        gapped[4..36].copy_from_slice(&U256::from(64).to_be_bytes::<32>());
        gapped.splice(36..36, [0u8; 32]);

        for spec in [
            TempoHardfork::Genesis,
            TempoHardfork::T10,
            TempoHardfork::T11,
            TempoHardfork::T12,
        ] {
            for suffix_len in [0, 1, 32, 33] {
                let mut calldata = canonical.clone();
                calldata.extend(vec![0xff; suffix_len]);
                let result = decode_precompile_call::<Calls>(&calldata, spec);
                let expected_success = suffix_len == 0 || !spec.is_t11() || spec.is_t12();
                assert_eq!(result.is_ok(), expected_success, "{spec:?}, {suffix_len}");
                if let Ok(decoded) = result {
                    assert_eq!(decoded.abi_encode(), canonical, "{spec:?}");
                }
            }
            // Allowing a suffix must not permit gaps inside the encoding.
            assert_eq!(
                decode_precompile_call::<Calls>(&gapped, spec).is_ok(),
                !spec.is_t11(),
                "{spec:?}"
            );
            assert!(
                decode_precompile_call::<Calls>(&canonical[..canonical.len() - 1], spec).is_err()
            );
        }
    }

    #[test]
    fn t12_trailing_bytes_keep_other_strict_checks() {
        use crate::tempo::hardfork::TempoHardfork;
        type Calls = ITestMemoryDispatch::ITestMemoryDispatchCalls;
        let canonical = ITestMemoryDispatch::setPayloadsCall {
            first: Bytes::from_static(&[1]),
            second: Bytes::from_static(&[2]),
        }
        .abi_encode();
        let mut overlap = canonical.clone();
        overlap[36..68].copy_from_slice(&U256::from(64).to_be_bytes::<32>());
        let mut padding = canonical.clone();
        *padding.last_mut().unwrap() = 1;
        let mut gap = canonical.clone();
        gap.splice(68..68, [0; 32]);
        gap[4..36].copy_from_slice(&U256::from(96).to_be_bytes::<32>());
        gap[36..68].copy_from_slice(&U256::from(160).to_be_bytes::<32>());

        for input in [&overlap, &padding, &gap] {
            for suffix in [&[][..], &[0xff][..], &[0; 32][..]] {
                let mut calldata = input.clone();
                calldata.extend_from_slice(suffix);
                assert!(decode_precompile_call::<Calls>(&calldata, TempoHardfork::T12).is_err());
            }
        }

        let mut flag = ITestTrailingDispatch::pairCall { a: 1, b: true }.abi_encode();
        flag[67] = 2;
        flag.push(0xff);
        assert!(
            decode_precompile_call::<ITestTrailingDispatch::ITestTrailingDispatchCalls>(
                &flag,
                TempoHardfork::T12,
            )
            .is_err()
        );
    }

    // Mirrors alloy-sol-types 1.7.3 `validate_allow_trailing_bytes_accepts_encoded_prefixes`.
    #[test]
    fn t12_accepts_every_canonical_prefix_with_suffix() {
        use crate::tempo::hardfork::TempoHardfork;
        type Calls = ITestTrailingDispatch::ITestTrailingDispatchCalls;
        let calls = [
            Calls::noArgs(ITestTrailingDispatch::noArgsCall {}),
            Calls::pair(ITestTrailingDispatch::pairCall { a: 42, b: true }),
            Calls::mixed(ITestTrailingDispatch::mixedCall {
                a: Bytes::from_static(&[0x12, 0x34]),
                b: vec!["hello".into(), String::new()],
            }),
            Calls::list(ITestTrailingDispatch::listCall { a: vec![] }),
        ];
        for call in calls {
            for suffix in [&[][..], &[0xff][..], &[0xaa; 32][..], &[0xbb; 33][..]] {
                let mut calldata = call.abi_encode();
                calldata.extend_from_slice(suffix);
                assert_eq!(
                    decode_precompile_call::<Calls>(&calldata, TempoHardfork::T12)
                        .unwrap()
                        .abi_encode(),
                    call.abi_encode()
                );
                assert_eq!(
                    decode_precompile_call::<Calls>(&calldata, TempoHardfork::T11).is_ok(),
                    suffix.is_empty()
                );
            }
        }
    }

    #[test]
    fn duplicate_validation_charges_before_checking_and_only_from_t11() {
        use crate::tempo::hardfork::TempoHardfork;
        for (spec, limit, expected) in [
            (TempoHardfork::T10, 0, Ok(true)),
            (TempoHardfork::T11, 59, Err(TempoPrecompileError::OutOfGas)),
            (TempoHardfork::T11, 60, Ok(true)),
        ] {
            let mut provider = TestStorageProvider::new(spec);
            provider.set_gas_limit(limit);
            StorageCtx::enter(&mut provider, || {
                assert_eq!(has_duplicates_metered(&mut StorageCtx, [2, 1, 2]), expected);
            });
        }
    }

    #[test]
    fn abi_decoder_rejects_allocation_above_limit() {
        let mut calldata = ITestMemoryDispatch::setValuesCall::SELECTOR.to_vec();
        calldata.extend(U256::from(32).to_be_bytes::<32>());
        calldata.extend(U256::from(ABI_DECODER_MEMORY_LIMIT as u64).to_be_bytes::<32>());

        for spec in [
            crate::tempo::hardfork::TempoHardfork::T10,
            crate::tempo::hardfork::TempoHardfork::T11,
            crate::tempo::hardfork::TempoHardfork::T12,
        ] {
            let result = ITestMemoryDispatch::ITestMemoryDispatchCalls::abi_decode_with_config(
                &calldata,
                abi_decoder_config(spec),
            );
            assert!(result.is_err());
            let mut with_suffix = calldata.clone();
            with_suffix.push(0xff);
            for input in [&calldata, &with_suffix] {
                let result = decode_precompile_call::<ITestMemoryDispatch::ITestMemoryDispatchCalls>(
                    input, spec,
                );
                assert!(result.is_err(), "{spec:?}");
            }
        }
    }

    #[test]
    fn input_cost_increases_at_t11() {
        for (spec, one_word, two_words) in [
            (crate::tempo::hardfork::TempoHardfork::T10, 6, 12),
            (crate::tempo::hardfork::TempoHardfork::T11, 30, 60),
        ] {
            let mut storage = TestStorageProvider::new(spec);
            StorageCtx::enter(&mut storage, || {
                assert_eq!(input_cost(0), 0);
                assert_eq!(input_cost(1), one_word);
                assert_eq!(input_cost(32), one_word);
                assert_eq!(input_cost(33), two_words);
            });
        }
    }

    // Mirrors official v1.16.0 lib.rs `test_precompile_static_calls` (TIP-20, T11 vs T12).
    #[test]
    fn static_call_mutation_reverts_before_t12_and_halts_from_t12() {
        use revm::precompile::PrecompileStatus;

        let admin = Address::repeat_byte(0xa6);
        for spec in [
            crate::tempo::hardfork::TempoHardfork::T11,
            crate::tempo::hardfork::TempoHardfork::T12,
        ] {
            let mut provider = TestStorageProvider::new(spec);
            StorageCtx::enter(&mut provider, || {
                tip20::TIP20Token::from_address_unchecked(PATH_USD_ADDRESS).initialize(
                    Address::ZERO,
                    "Path USD",
                    "pathUSD",
                    "USD",
                    PATH_USD_ADDRESS,
                    admin,
                )
            })
            .unwrap();
            provider.set_static(true);
            let call = |calldata: Vec<u8>, provider: &mut TestStorageProvider| {
                StorageCtx::enter(provider, || {
                    tip20::TIP20Token::from_address_unchecked(PATH_USD_ADDRESS)
                        .call(&calldata, admin)
                })
                .unwrap()
            };

            let transfer = call(
                tip20::ITIP20::transferCall { to: admin, amount: U256::ZERO }.abi_encode(),
                &mut provider,
            );
            if spec.is_t12() {
                assert_eq!(
                    transfer.status,
                    PrecompileStatus::Halt(PrecompileHalt::other_static(
                        "state change during static call"
                    ))
                );
                assert!(transfer.bytes.is_empty());
            } else {
                assert!(transfer.status.is_revert());
                StaticCallNotAllowed::abi_decode(&transfer.bytes).unwrap();
            }

            // Views stay callable in a static context.
            let balance = call(
                tip20::ITIP20::balanceOfCall { account: admin }.abi_encode(),
                &mut provider,
            );
            assert!(balance.is_success(), "{spec:?}");
        }
    }

    #[test]
    fn t11_input_cost_is_charged_before_decode() {
        let mut storage = TestStorageProvider::new(crate::tempo::hardfork::TempoHardfork::T11);
        storage.set_gas_limit(29);
        StorageCtx::enter(&mut storage, || {
            let result = nonce::NonceManager::new().call(&[0], Address::ZERO);
            assert!(matches!(
                result,
                Ok(ref output) if output.status == revm::precompile::PrecompileStatus::Halt(revm::precompile::PrecompileHalt::OutOfGas)
            ));
        });
    }

    #[test]
    fn caller_gas_allowance_uses_valid_inferred_tip20_balance() {
        use crate::tempo::{
            precompile::tip20::ITIP20,
            tx::TempoTxEnv,
        };
        use revm::{
            context::TxEnv,
            database::{in_memory_db::CacheDB, EmptyDB},
            primitives::TxKind,
        };

        fn short_currency(value: &[u8; 3]) -> U256 {
            let mut word = [0u8; 32];
            word[..3].copy_from_slice(value);
            word[31] = 6;
            U256::from_be_bytes(word)
        }

        let payer = Address::repeat_byte(0x11);
        let inferred = address!("0x20c0000000000000000000000000000000000011");
        let input = ITIP20::transferCall {
            to: Address::repeat_byte(0x22),
            amount: U256::ONE,
        }
        .abi_encode()
        .into();
        let tx = TempoTxEnv {
            base: TxEnv {
                caller: payer,
                kind: TxKind::Call(inferred),
                data: input,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_storage(inferred, U256::from(4), short_currency(b"EUR"))
            .unwrap();
        db.insert_account_storage(inferred, payer.mapping_slot(U256::from(9)), U256::from(77))
            .unwrap();
        db.insert_account_storage(
            DEFAULT_FEE_TOKEN,
            payer.mapping_slot(U256::from(9)),
            U256::from(9),
        )
        .unwrap();

        let allowance = |db: &CacheDB<EmptyDB>| {
            tempo_caller_gas_allowance(db, &tx, payer, 1_000_000_000_000, 1_782_223_200, 4217)
        };
        assert_eq!(allowance(&db), Some(9));

        db.insert_account_storage(inferred, U256::from(4), short_currency(b"USD"))
            .unwrap();
        assert_eq!(allowance(&db), Some(77));
    }

    #[test]
    fn caller_gas_allowance_uses_t13_fallback_fee_tokens() {
        use crate::tempo::{hardfork::TempoHardfork, tx::TempoTxEnv};
        use revm::{
            context::TxEnv,
            database::{in_memory_db::CacheDB, EmptyDB},
            primitives::TxKind,
        };

        const T12_TIME: u64 = 1_791_900_000;
        const T13_TIME: u64 = 1_793_718_000;
        let payer = Address::repeat_byte(0x11);
        let [path_usd, ousd] = *TempoHardfork::T13.fallback_fee_tokens() else {
            panic!("T13 has two fallback fee tokens");
        };
        // gas_limit * gas_price / 1e12 = 1_000_000 token units.
        let tx = TempoTxEnv {
            base: TxEnv {
                caller: payer,
                kind: TxKind::Call(Address::repeat_byte(0x33)),
                gas_limit: 1_000_000,
                ..Default::default()
            },
            ..Default::default()
        };
        let allowance = |path_usd_balance: u64, ousd_balance: u64, timestamp: u64| {
            let mut db = CacheDB::new(EmptyDB::default());
            for (token, balance) in [(path_usd, path_usd_balance), (ousd, ousd_balance)] {
                db.insert_account_storage(
                    token,
                    payer.mapping_slot(U256::from(9)),
                    U256::from(balance),
                )
                .unwrap();
            }
            tempo_caller_gas_allowance(&db, &tx, payer, 1_000_000_000_000, timestamp, 4217)
        };

        assert_eq!(allowance(10, 2_000_000, T13_TIME), Some(2_000_000));
        // No token covers the bound: cap it by the largest fallback balance.
        assert_eq!(allowance(10, 20, T13_TIME), Some(20));
        assert_eq!(allowance(10, 2_000_000, T12_TIME), Some(10));
    }

    #[test]
    fn zone_factory_registration_activates_at_t10() {
        let mut t9 = PrecompilesMap::from_static(Precompiles::new(PrecompileSpecId::OSAKA));
        extend_tempo_precompiles(&mut t9, 4217, crate::tempo::hardfork::TempoHardfork::T9);
        assert!(t9.get(&ZONE_FACTORY_ADDRESS).is_none());

        let mut t10 = PrecompilesMap::from_static(Precompiles::new(PrecompileSpecId::OSAKA));
        extend_tempo_precompiles(&mut t10, 4217, crate::tempo::hardfork::TempoHardfork::T10);
        assert!(t10.get(&ZONE_FACTORY_ADDRESS).is_some());
        assert!(t10.get(&ZONE_PORTAL_IMPL_ADDRESS).is_none());
        assert!(t10.get(&ZONE_VERIFIER_ADDRESS).is_none());
        assert!(t10.get(&ZONE_MESSENGER_ADDRESS).is_none());
    }
}
