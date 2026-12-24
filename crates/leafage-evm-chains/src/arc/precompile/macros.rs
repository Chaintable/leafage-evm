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

/// Macro for creating stateful precompiles with function-selector dispatch and revert
/// conversion. Gas accounting and ABI decoding are the arm body's responsibility.
///
/// # Syntax
/// ```rust,ignore
/// precompile!(fn_name, evm, message, gas_counter, hardfork_flags; {
///     Interface::functionCall => |calldata_bytes| {
///         // Must evaluate to Result<PrecompileOutput, PrecompileError>.
///         // `calldata_bytes` is the input after the 4-byte selector.
///     },
///     // Additional functions...
/// });
/// ```
///
/// The generated function takes the EVM, the call's message and gas, and the
/// `ArcHardforkFlags`, and returns `Result<PrecompileOutput, PrecompileError>`.
/// If the calldata is shorter than 4 bytes or the selector is unknown, the macro
/// charges `PRECOMPILE_EARLY_REVERT_GAS_PENALTY` and returns a revert.
///
/// # Example
/// ```rust,ignore
/// precompile!(run_counter_precompile, evm, message, gas_counter, hardfork_flags; {
///     ICounter::incrementCall => |_input| {
///         let output = read(evm, ADDRESS, KEY, gas_counter, hardfork_flags)?;
///         let new_value = U256::from_be_slice(&output) + U256::from(1);
///
///         write(
///             evm,
///             ADDRESS,
///             KEY,
///             &new_value.to_be_bytes_vec(),
///             gas_counter,
///             hardfork_flags,
///         )?;
///
///         Ok(PrecompileOutput::new(new_value.abi_encode().into()))
///     },
///     ICounter::getCountCall => |_input| {
///         let output = read(evm, ADDRESS, KEY, gas_counter, hardfork_flags)?;
///
///         Ok(PrecompileOutput::new(output))
///     },
/// });
/// ```
///
/// The macro handles:
/// - Function selector matching
/// - Fallback revert (with gas penalty) for unknown selectors or truncated input
///
/// ABI decoding, gas accounting, and output encoding remain the arm body's job; use
/// `helpers::abi_decode_raw_with_zero6_validation` on the supplied calldata bytes when
/// you need the decoded arguments.
macro_rules! precompile {
    ($fn_name:ident, $evm:ident, $message:ident, $gas_counter:ident, $hardfork_flags:ident; {
        $(
            $fn_call:path => |$arg:ident| $body:expr
        ),* $(,)?
    }) => {
        // The signature verifiers use neither state nor the message.
        #[allow(unused_variables)]
        pub(crate) fn $fn_name(
            $evm: &mut evm2::Evm<'_, $crate::arc::ArcEvmTypes>,
            $message: &evm2::interpreter::Message<$crate::arc::ArcEvmTypes>,
            $gas_counter: &mut evm2::interpreter::GasTracker,
            $hardfork_flags: $crate::arc::ArcHardforkFlags,
        ) -> evm2::precompiles::PrecompileResult {
            let input_bytes = $evm.message_input($message);

            if input_bytes.len() < 4 {
                return Err($crate::arc::precompile::helpers::new_reverted_with_penalty(
                    $gas_counter, PRECOMPILE_EARLY_REVERT_GAS_PENALTY, "Input too short"));
            }

            let selector: [u8; 4] = input_bytes[0..4].try_into().unwrap();

            match selector {
                $(
                    sel if sel == <$fn_call>::SELECTOR => {
                        let $arg = input_bytes.get(4..).unwrap_or_default();
                        $body
                    }
                ),*
                _ => Err($crate::arc::precompile::helpers::new_reverted_with_penalty(
                    $gas_counter, PRECOMPILE_EARLY_REVERT_GAS_PENALTY, "Invalid selector")),
            }
        }
    };
}

pub(super) use precompile;
