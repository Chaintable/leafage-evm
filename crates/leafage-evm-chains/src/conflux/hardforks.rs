//! Conflux versions that change eSpace execution, with their mainnet
//! activation epochs (conflux-rust `crates/config/src/configuration.rs`).

use revm::primitives::hardfork::SpecId;

/// Conflux eSpace mainnet.
pub const CONFLUX_ESPACE_MAINNET_CHAIN_ID: u64 = 1030;

/// First epoch of v2.4 (`base_fee_burn_transition_height`), from which eSpace
/// enforces the CIP-130 minimum gas limit, see [`crate::conflux::min_gas_limit`].
pub const V2_4_EPOCH: u64 = 101_900_000;

/// First epoch of v3.0 (`eoa_code_transition_height`).
pub const V3_0_EPOCH: u64 = 129_680_000;

/// First epoch of v3.1 (`osaka_opcode_transition_height`).
pub const V3_1_EPOCH: u64 = 155_140_000;

/// The eSpace execution rules of a Conflux version. Each runs on the Ethereum
/// spec of [`ConfluxHardfork::eth_spec`], with the eSpace gas schedule of
/// [`crate::conflux::conflux_cfg_env`] on top.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConfluxHardfork {
    /// v3.0: CIP-645 brings the gas schedule in line with Ethereum's
    /// (EIP-1884, EIP-2028, EIP-2200, EIP-2929, EIP-3529, EIP-3860, ...) and
    /// adds EIP-7702, EIP-2537, EIP-2935 and EIP-7623, as Prague does.
    V3_0,
    /// v3.1: CLZ (CIP-166), P256VERIFY (CIP-167) and the ModExp bounds and
    /// repricing (CIP-174), the EVM side of Osaka. eSpace has no EIP-7825
    /// transaction gas cap; conflux-rust's pool takes a transaction up to half
    /// the block gas limit.
    #[default]
    V3_1,
}

impl ConfluxHardfork {
    /// The version active at `epoch` on eSpace mainnet. Epochs before v3.0
    /// get v3.0, as the older schedule is not modelled.
    pub fn mainnet_at(epoch: u64) -> Self {
        if epoch >= V3_1_EPOCH {
            Self::V3_1
        } else {
            Self::V3_0
        }
    }

    /// The Ethereum spec with this version's instruction set and precompiles.
    pub const fn eth_spec(self) -> SpecId {
        match self {
            Self::V3_0 => SpecId::PRAGUE,
            Self::V3_1 => SpecId::OSAKA,
        }
    }
}

impl From<ConfluxHardfork> for SpecId {
    fn from(fork: ConfluxHardfork) -> Self {
        fork.eth_spec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mainnet_versions_follow_the_epoch() {
        for (epoch, fork) in [
            (36_935_000, ConfluxHardfork::V3_0),
            (V3_0_EPOCH - 1, ConfluxHardfork::V3_0),
            (V3_0_EPOCH, ConfluxHardfork::V3_0),
            (V3_1_EPOCH - 1, ConfluxHardfork::V3_0),
            (V3_1_EPOCH, ConfluxHardfork::V3_1),
            (u64::MAX, ConfluxHardfork::V3_1),
        ] {
            assert_eq!(ConfluxHardfork::mainnet_at(epoch), fork, "epoch {epoch}");
        }
        assert_eq!(SpecId::from(ConfluxHardfork::V3_0), SpecId::PRAGUE);
        assert_eq!(SpecId::from(ConfluxHardfork::V3_1), SpecId::OSAKA);
        assert_eq!(ConfluxHardfork::default(), ConfluxHardfork::V3_1);
    }
}
