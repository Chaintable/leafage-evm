use super::abi::IArbStatistics;
use super::state::ArbStorage;
use super::util::{dispatch, finish_call};
use super::ArbPrecompileInput;
use crate::arbitrum::host::ArbHost;
use crate::arbitrum::precompile::result::PrecompileResult;
use alloy::primitives::U256;

pub(super) struct ArbStatistics;

impl ArbStatistics {
    pub(super) fn run<H: ArbHost>(input: ArbPrecompileInput<'_, H>) -> PrecompileResult {
        let gas_limit = input.gas;
        let data = input.data;
        let context = input.context;
        dispatch::<IArbStatistics::IArbStatisticsCalls>(data, gas_limit, |call, initial_gas| {
            let storage = ArbStorage::new_with_initial_gas(context, gas_limit, initial_gas);
            match call {
                IArbStatistics::IArbStatisticsCalls::getStats(_) => {
                    finish_call::<IArbStatistics::getStatsCall>(
                        gas_limit,
                        storage.gas_used,
                        (
                            storage.current_l2_block_number(),
                            U256::ZERO,
                            U256::ZERO,
                            U256::ZERO,
                            U256::ZERO,
                            U256::ZERO,
                        )
                            .into(),
                    )
                }
            }
        })
    }
}
