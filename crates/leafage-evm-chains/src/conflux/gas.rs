//! The eSpace gas schedule on top of Ethereum's.
//!
//! conflux-rust multiplies every charge for new state by `Spec::evm_gas_ratio`
//! (2 on mainnet) in eSpace: `SSTORE` of a new slot (`gasometer.rs`), a value
//! transfer or `SELFDESTRUCT` to a new account, the code deposit
//! (`context.rs`) and the EIP-7702 per-authorization charge
//! (`executive/mod.rs`). It also allows 48 KiB of contract code.

use super::hardforks::ConfluxHardfork;
use leafage_evm_types::{CfgEnv, MainnetSpecId};
use revm::context_interface::cfg::gas_params::GasId;
use revm::interpreter::gas::{CODEDEPOSIT, NEWACCOUNT, SSTORE_SET, WARM_STORAGE_READ_COST};
use revm::primitives::eip7702::PER_EMPTY_ACCOUNT_COST;

/// `Spec::evm_gas_ratio`: how many times Ethereum's price eSpace charges for
/// new state.
pub const EVM_GAS_RATIO: u64 = 2;

/// `Spec::create_data_limit`.
pub const MAX_CODE_SIZE: usize = 49_152;

/// The EIP-3860 limit of conflux-rust (CIP-645), the same as the code size
/// limit rather than twice it.
pub const MAX_INITCODE_SIZE: usize = 49_152;

/// CIP-130: the gas limit a transaction needs per byte of its data.
pub const MIN_GAS_LIMIT_PER_DATA_BYTE: u64 = 100;

/// The least gas limit eSpace takes for a transaction with `data_len` bytes
/// of data, since v2.4 (CIP-130, `check_gas_limit_with_calldata` in
/// conflux-rust). It bounds the limit only: the gas charged is unchanged.
pub fn min_gas_limit(data_len: usize) -> u64 {
    (data_len as u64).saturating_mul(MIN_GAS_LIMIT_PER_DATA_BYTE)
}

/// `cfg` running `fork` with the eSpace gas schedule.
pub fn conflux_cfg_env<S>(cfg: CfgEnv<S>, fork: ConfluxHardfork) -> CfgEnv<MainnetSpecId> {
    // A new slot costs twice `SSTORE_SET`; the warm read is the static part.
    // Writing the original zero back in the same transaction refunds all of it
    // but that read, as on Ethereum.
    let sstore_set = SSTORE_SET * EVM_GAS_RATIO - WARM_STORAGE_READ_COST;
    let mut cfg = cfg.with_spec_and_mainnet_gas_params(fork.eth_spec());
    cfg.gas_params.override_gas([
        (GasId::sstore_set_without_load_cost(), sstore_set),
        (GasId::sstore_set_refund(), sstore_set),
        (GasId::new_account_cost(), NEWACCOUNT * EVM_GAS_RATIO),
        (
            GasId::new_account_cost_for_selfdestruct(),
            NEWACCOUNT * EVM_GAS_RATIO,
        ),
        (GasId::code_deposit_cost(), CODEDEPOSIT * EVM_GAS_RATIO),
        (
            GasId::tx_eip7702_regular_gas(),
            PER_EMPTY_ACCOUNT_COST * EVM_GAS_RATIO,
        ),
        // conflux-rust works out the refund for an existing authority but
        // only applies it in its `align_evm` test mode.
        (GasId::tx_eip7702_regular_refund(), 0),
    ]);
    cfg.limit_contract_code_size = Some(MAX_CODE_SIZE);
    cfg.limit_contract_initcode_size = Some(MAX_INITCODE_SIZE);
    // No EIP-7825: revm reads an unset cap as Osaka's.
    cfg.tx_gas_limit_cap.get_or_insert(u64::MAX);
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;
    use revm::context_interface::context::SStoreResult;
    use revm::context_interface::Cfg;
    use revm::primitives::U256;

    fn sstore(original: u64, present: u64, new: u64) -> SStoreResult {
        SStoreResult {
            original_value: U256::from(original),
            present_value: U256::from(present),
            new_value: U256::from(new),
        }
    }

    #[test]
    fn new_state_costs_twice_ethereum() {
        for fork in [ConfluxHardfork::V3_0, ConfluxHardfork::V3_1] {
            let cfg = conflux_cfg_env(CfgEnv::<MainnetSpecId>::default(), fork);
            assert_eq!(cfg.spec, fork.eth_spec());
            let gas = &cfg.gas_params;

            // Warm SSTORE of a new slot: 40000, as conflux-rust charges.
            let set = sstore(0, 0, 1);
            assert_eq!(
                gas.sstore_static_gas() + gas.sstore_dynamic_gas(true, &set, false),
                40_000
            );
            // Cold: plus the EIP-2929 cold slot cost.
            assert_eq!(
                gas.sstore_static_gas() + gas.sstore_dynamic_gas(true, &set, true),
                42_100
            );
            // Writing the original zero back refunds 40000 - 100.
            assert_eq!(gas.sstore_refund(true, &sstore(0, 1, 0)), 39_900);
            // The rest of SSTORE is Ethereum's.
            let reset = sstore(1, 1, 2);
            assert_eq!(
                gas.sstore_static_gas() + gas.sstore_dynamic_gas(true, &reset, false),
                2_900
            );
            assert_eq!(gas.sstore_refund(true, &sstore(1, 1, 0)), 4_800);
            assert_eq!(gas.sstore_refund(true, &sstore(1, 2, 1)), 2_800);

            assert_eq!(gas.new_account_cost(true, true), 50_000);
            assert_eq!(gas.new_account_cost(true, false), 0);
            assert_eq!(gas.new_account_cost_for_selfdestruct(), 50_000);
            assert_eq!(gas.code_deposit_cost(10), 4_000);
            assert_eq!(gas.tx_eip7702_per_empty_account_cost(), 50_000);
            assert_eq!(gas.tx_eip7702_auth_refund_regular(), 0);

            assert_eq!(cfg.limit_contract_code_size, Some(49_152));
            assert_eq!(cfg.limit_contract_initcode_size, Some(49_152));
            assert_eq!(cfg.tx_gas_limit_cap(), u64::MAX);
        }
        let mut configured = CfgEnv::<MainnetSpecId>::default();
        configured.tx_gas_limit_cap = Some(50_000_000);
        let cfg = conflux_cfg_env(configured, ConfluxHardfork::V3_1);
        assert_eq!(cfg.tx_gas_limit_cap(), 50_000_000);
    }

    #[test]
    fn min_gas_limit_is_100_per_data_byte() {
        assert_eq!(min_gas_limit(0), 0);
        assert_eq!(min_gas_limit(1_000), 100_000);
    }
}
