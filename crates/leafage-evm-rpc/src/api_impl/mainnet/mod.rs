use alloy::primitives::U256;
use alloy_evm::eth::spec::EthSpec;
use leafage_evm_chains::eth::mainnet::ETH_MAINNET_CHAIN_ID;
use leafage_evm_types::MainnetSpecId;

pub mod api;

pub mod evm;

pub(crate) mod trace;

pub(super) fn ethereum_forks(chain_id: u64, fixed: bool) -> Option<EthSpec> {
    match chain_id {
        _ if fixed => None,
        ETH_MAINNET_CHAIN_ID => Some(EthSpec::mainnet()),
        11_155_111 => Some(EthSpec::sepolia()),
        _ => None,
    }
}

pub(super) fn spec_at(forks: &EthSpec, timestamp: U256, number: U256) -> MainnetSpecId {
    alloy_evm::spec_by_timestamp_and_block_number(
        forks,
        timestamp.saturating_to(),
        number.saturating_to(),
    )
}

pub(crate) const APERTUM_CHAIN_ID: u64 = 2786;

// Source: avalanchego v1.15.0, graft/subnet-evm/params/hooks_libevm.go:
// https://github.com/ava-labs/avalanchego/blob/v1.15.0/graft/subnet-evm/params/hooks_libevm.go#L33
// (params.InvalidateDelegateUnix). Apertum runs this Subnet-EVM release.
pub(crate) const APERTUM_INVALIDATE_DELEGATE_TIMESTAMP: u64 = 1_754_107_200;
pub(crate) const APERTUM_GRANITE_TIMESTAMP: u64 = 1_763_568_000;
