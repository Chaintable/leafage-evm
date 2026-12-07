// Copyright 2026 Circle Internet Group, Inc. All rights reserved.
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

//! Ed25519 verification: ZIP-215 signature rules plus a stricter public-key policy.

use super::helpers::{
    record_cost_or_out_of_gas, PrecompileErrorOrRevert, ERR_EXECUTION_REVERTED,
    PRECOMPILE_EARLY_REVERT_GAS_PENALTY,
};
use super::macros::precompile;
use alloy::primitives::{address, Address};
use alloy::sol_types::{abi, sol, SolCall, SolType, SolValue};
use curve25519_dalek_ng::edwards::CompressedEdwardsY;
use ed25519_consensus::{Signature, VerificationKey};
use revm::interpreter::Gas;
use revm::precompile::PrecompileOutput;

pub const ED25519_ADDRESS: Address = address!("1800000000000000000000000000000000000006");

const VERIFY_BASE_GAS: u64 = 25_000;
const GAS_PER_MSG_WORD: u64 = 22;

const VK_LEN: usize = 32;
const SIG_LEN: usize = 64;

const ERR_INVALID_VERIFYING_KEY: &str = "Invalid verifying key";

sol! {
    interface IEd25519 {
        /// Returns whether `sig` is a valid ZIP-215 signature. Reverts unless `vk` canonically
        /// encodes a point of prime order.
        function verifyEd25519(bytes calldata vk, bytes calldata message, bytes calldata sig) external view returns (bool isValid);
    }
}

type CallParams<'a> = <IEd25519::verifyEd25519Call as SolCall>::Parameters<'a>;
type CallTokens<'a> = <IEd25519::verifyEd25519Call as SolCall>::Token<'a>;

/// Accepts only canonical encodings of prime-order points.
///
/// The check order is consensus-relevant: it selects the revert data contracts can read.
fn check_verifying_key(vk: &[u8; VK_LEN]) -> Result<(), &'static str> {
    let point = CompressedEdwardsY(*vk)
        .decompress()
        .ok_or(ERR_INVALID_VERIFYING_KEY)?;
    if point.compress().to_bytes() != *vk {
        return Err("Non-canonical verifying key");
    }
    if point.is_small_order() {
        return Err("Small-order verifying key");
    }
    if !point.is_torsion_free() {
        return Err("Mixed-order verifying key");
    }
    Ok(())
}

precompile!(run_ed25519, precompile_input, hardfork_flags; {
    IEd25519::verifyEd25519Call => |input| {
        (|| -> Result<PrecompileOutput, PrecompileErrorOrRevert> {
            let _ = hardfork_flags;
            let mut gas_counter = Gas::new(precompile_input.gas);
            let early_revert = |message| {
                PrecompileErrorOrRevert::new_reverted_with_penalty(
                    gas_counter,
                    PRECOMPILE_EARLY_REVERT_GAS_PENALTY,
                    message,
                )
            };

            // Validated decode that keeps the byte arguments borrowed from the input.
            let (vk, message, sig) = abi::decode_sequence::<CallTokens<'_>>(input)
                .and_then(|tokens| CallParams::<'_>::type_check(&tokens).map(|()| tokens))
                .map_err(|_| early_revert(ERR_EXECUTION_REVERTED))?;
            let vk = <[u8; VK_LEN]>::try_from(vk.as_slice())
                .map_err(|_| early_revert("Invalid verifying key length"))?;
            let sig = <[u8; SIG_LEN]>::try_from(sig.as_slice())
                .map_err(|_| early_revert("Invalid signature length"))?;
            let message = message.as_slice();

            // GAS_PER_MSG_WORD (22) < 32, so the product cannot exceed u64::MAX
            let msg_word_gas = (message.len() as u64).div_ceil(32) * GAS_PER_MSG_WORD;
            record_cost_or_out_of_gas(&mut gas_counter, VERIFY_BASE_GAS)?;
            record_cost_or_out_of_gas(&mut gas_counter, msg_word_gas)?;

            let revert = |message| PrecompileErrorOrRevert::new_reverted(gas_counter, message);
            check_verifying_key(&vk).map_err(revert)?;
            let vk = VerificationKey::try_from(vk).map_err(|_| revert(ERR_INVALID_VERIFYING_KEY))?;
            let is_valid = vk.verify(&Signature::from(sig), message).is_ok();

            Ok(PrecompileOutput::new(
                gas_counter.used(),
                is_valid.abi_encode().into(),
                precompile_input.reservoir,
            ))
        })()
    },
});
