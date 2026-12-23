// Copyright 2025 Circle Internet Group, Inc. All rights reserved.
//
// SPDX-License-Identifier: Apache-2.0

pub(crate) mod call_from;
mod ed25519;
mod helpers;
mod macros;
mod native_coin_authority;
mod native_coin_control;
mod pq;
mod system_accounting;

use super::ArcEvmTypes;
use crate::arc::{ArcHardfork, ArcHardforkFlags};
use alloy::primitives::Address;
use evm2::{
    evm::{
        precompile::{PrecompileOutput, PrecompileProvider},
        PrewarmSet,
    },
    interpreter::{GasTracker, Message},
    precompiles::{
        MovePrecompileError, PrecompileError, PrecompileId, PrecompileResult, Precompiles,
    },
    Evm, SpecId,
};

use call_from::CALL_FROM_ADDRESS;
use ed25519::ED25519_ADDRESS;
pub(crate) use helpers::{
    revert_message_to_bytes, ERR_BLOCKED_ADDRESS, ERR_SELFDESTRUCTED_BALANCE_INCREASED,
    ERR_ZERO_ADDRESS,
};
pub(crate) use native_coin_authority::NATIVE_COIN_AUTHORITY_ADDRESS;
pub use native_coin_control::NATIVE_COIN_CONTROL_ADDRESS;
use pq::PQ_ADDRESS;
use system_accounting::SYSTEM_ACCOUNTING_ADDRESS;

type ArcPrecompile = fn(
    &mut Evm<'_, ArcEvmTypes>,
    &Message<ArcEvmTypes>,
    &mut GasTracker,
    ArcHardforkFlags,
) -> PrecompileResult;

/// The Arc precompile at `address`, if the active hardforks have one there.
fn arc_precompile(address: &Address, hardfork_flags: ArcHardforkFlags) -> Option<ArcPrecompile> {
    match *address {
        NATIVE_COIN_AUTHORITY_ADDRESS => Some(native_coin_authority::run_native_coin_authority),
        NATIVE_COIN_CONTROL_ADDRESS => Some(native_coin_control::run_native_coin_control),
        SYSTEM_ACCOUNTING_ADDRESS => Some(system_accounting::run_system_accounting),
        CALL_FROM_ADDRESS if hardfork_flags.is_active(ArcHardfork::Zero7) => {
            Some(call_from::run_call_from)
        }
        PQ_ADDRESS if hardfork_flags.is_active(ArcHardfork::Zero6) => Some(pq::run_pq),
        ED25519_ADDRESS if hardfork_flags.is_active(ArcHardfork::Zero9) => {
            Some(ed25519::run_ed25519)
        }
        _ => None,
    }
}

/// The precompiles of Arc's Ethereum specification plus the Arc precompiles, looked up by address.
#[derive(Clone, Debug)]
pub struct ArcPrecompiles {
    base: Precompiles<ArcEvmTypes>,
    hardfork_flags: ArcHardforkFlags,
}

impl ArcPrecompiles {
    pub fn new(hardfork_flags: ArcHardforkFlags) -> Self {
        Self {
            base: Precompiles::base(SpecId::from(hardfork_flags)),
            hardfork_flags,
        }
    }
}

impl PrecompileProvider<ArcEvmTypes> for ArcPrecompiles {
    // Only the Ethereum precompiles start warm; Arc's are looked up on use.
    fn addresses(&self) -> Vec<Address> {
        PrecompileProvider::<ArcEvmTypes>::addresses(&self.base)
    }

    fn warm_addresses(&self, warm: &mut PrewarmSet) {
        self.base.warm_addresses(warm);
    }

    fn precompile_ids(&self) -> Vec<(Address, PrecompileId)> {
        self.base.precompile_ids()
    }

    fn contains(&self, address: &Address) -> bool {
        PrecompileProvider::<ArcEvmTypes>::contains(&self.base, address)
            || arc_precompile(address, self.hardfork_flags).is_some()
    }

    fn move_precompiles(
        &mut self,
        moves: &[(Address, Address)],
    ) -> Result<(), MovePrecompileError> {
        self.base.move_precompiles(moves)
    }

    fn execute(
        &mut self,
        evm: &mut Evm<'_, ArcEvmTypes>,
        message: &Message<ArcEvmTypes>,
        gas: &mut GasTracker,
    ) -> Option<Result<PrecompileOutput, PrecompileError>> {
        match arc_precompile(&message.call_target, self.hardfork_flags) {
            Some(run) => Some(run(evm, message, gas, self.hardfork_flags)),
            None => self.base.execute(evm, message, gas),
        }
    }
}

#[cfg(test)]
mod tests;
