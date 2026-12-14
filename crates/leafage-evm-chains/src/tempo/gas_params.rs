//! Tempo's evm2 gas schedule.
//!
//! Ported from Tempo writer: crates/hardfork/src/gas_params.rs (`configure_version`
//! without the TIP-1016 split, which Tempo runs disabled).

use crate::tempo::hardfork::TempoHardfork;
use evm2::{version::GasId, EvmFeatures, SpecId, Version};
use tempo_hardfork::constants::gas::{SSTORE_CREATE_COST, SSTORE_SET_COST};

// TIP-1000 total gas costs (used by T1)
const CONTRACT_CREATE_COST: u32 = 500_000;
const NEW_ACCOUNT_COST: u32 = 250_000;
const CODE_DEPOSIT_COST_T1: u32 = 1_000;
/// TIP-1000 intrinsic gas per EIP-7702 authorization from T1.
pub const EIP7702_PER_EMPTY_ACCOUNT_COST_T1: u32 = 12_500;

/// Applies Tempo's hardfork-specific gas parameters to an evm2 version.
pub fn configure_version(mut version: Version, spec: TempoHardfork) -> Version {
    version.features.remove(EvmFeatures::EIP8037);
    if spec.is_t1() {
        apply_t1(&mut version);
    }
    if spec.is_t7() {
        apply_t7(&mut version);
        version.gas_params[GasId::MaxRefundQuotient] = 1;
    }
    version
}

/// Creates an evm2 version with Tempo's hardfork-specific gas schedule.
pub fn version(spec: TempoHardfork) -> Version {
    configure_version(Version::new(SpecId::from(spec)), spec)
}

/// Applies the T1+ TIP-1000 costs.
fn apply_t1(version: &mut Version) {
    let gas = &mut version.gas_params;
    gas[GasId::SstoreSetWithoutLoadCost] = SSTORE_CREATE_COST as u32;
    gas[GasId::TxCreateCost] = CONTRACT_CREATE_COST;
    gas[GasId::Create] = CONTRACT_CREATE_COST;
    gas[GasId::NewAccountCost] = NEW_ACCOUNT_COST;
    gas[GasId::NewAccountCostForSelfdestruct] = NEW_ACCOUNT_COST;
    gas[GasId::CodeDepositCost] = CODE_DEPOSIT_COST_T1;
    gas[GasId::TxEip7702PerEmptyAccountCost] = EIP7702_PER_EMPTY_ACCOUNT_COST_T1;
    // Auth refund is disabled post-T1.
    gas[GasId::TxEip7702AuthRefund] = 0;
}

/// Applies the TIP-1060 SSTORE overrides on top of the T1 costs. The 245k
/// creditable portion of a creation is charged by the storage-credit hook.
fn apply_t7(version: &mut Version) {
    let gas = &mut version.gas_params;
    gas[GasId::SstoreSetWithoutLoadCost] = SSTORE_SET_COST as u32;
    gas[GasId::SstoreSetRefund] = SSTORE_SET_COST as u32;
    gas[GasId::SstoreClearingSlotRefund] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t1_and_t7_overrides() {
        let osaka = Version::new(SpecId::OSAKA).gas_params;
        assert_eq!(version(TempoHardfork::Genesis).gas_params, osaka);

        let t1 = version(TempoHardfork::T1).gas_params;
        assert_eq!(t1[GasId::SstoreSetWithoutLoadCost], 250_000);
        assert_eq!(t1[GasId::Create], 500_000);
        assert_eq!(t1[GasId::TxCreateCost], 500_000);
        assert_eq!(t1[GasId::NewAccountCost], 250_000);
        assert_eq!(t1[GasId::NewAccountCostForSelfdestruct], 250_000);
        assert_eq!(t1[GasId::CodeDepositCost], 1_000);
        assert_eq!(t1[GasId::TxEip7702PerEmptyAccountCost], 12_500);
        assert_eq!(t1[GasId::TxEip7702AuthRefund], 0);
        assert_eq!(t1[GasId::MaxRefundQuotient], osaka[GasId::MaxRefundQuotient]);
        assert_eq!(version(TempoHardfork::T6).gas_params, t1);

        let t7 = version(TempoHardfork::T7).gas_params;
        assert_eq!(t7[GasId::SstoreSetWithoutLoadCost], 5_000);
        assert_eq!(t7[GasId::SstoreSetRefund], 5_000);
        assert_eq!(t7[GasId::SstoreClearingSlotRefund], 0);
        assert_eq!(t7[GasId::MaxRefundQuotient], 1);
        assert_eq!(t7[GasId::Create], 500_000);
    }
}
