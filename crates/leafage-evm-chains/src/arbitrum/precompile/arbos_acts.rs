use super::abi::IArbosActs;
use super::util::{dispatch, sol_error_revert};
use super::ArbPrecompileInput;
use crate::arbitrum::host::ArbHost;
use crate::arbitrum::precompile::result::PrecompileResult;

pub(super) struct ArbosActs;

impl ArbosActs {
    pub(super) fn run<H: ArbHost>(input: ArbPrecompileInput<'_, H>) -> PrecompileResult {
        dispatch::<IArbosActs::IArbosActsCalls>(input.data, input.gas, |call, initial_gas| {
            match call {
                IArbosActs::IArbosActsCalls::startBlock(_)
                | IArbosActs::IArbosActsCalls::batchPostingReport(_)
                | IArbosActs::IArbosActsCalls::batchPostingReportV2(_) => {
                    sol_error_revert(input.gas, initial_gas, IArbosActs::CallerNotArbOS {})
                }
            }
        })
    }
}
