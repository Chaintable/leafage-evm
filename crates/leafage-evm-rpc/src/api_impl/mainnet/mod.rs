use alloy::primitives::{Address, U256};
use alloy_evm::eth::spec::{EthExecutorSpec, EthSpec};
use alloy_hardforks::{EthereumHardfork, EthereumHardforks, ForkCondition};
use leafage_evm_chains::eth::mainnet::ETH_MAINNET_CHAIN_ID;
use leafage_evm_types::MainnetSpecId;

pub mod api;

pub mod evm;

pub(crate) mod trace;

// https://github.com/eth-clients/mainnet/pull/20
pub(crate) const MAINNET_AMSTERDAM_TIMESTAMP: u64 = 1_800_974_423;

/// Use the same Ethereum schedule for RPC execution and archive replay.
/// Remove this wrapper once alloy-hardforks includes mainnet Amsterdam.
#[derive(Clone, Debug)]
pub(crate) struct EthereumSpec {
    inner: EthSpec,
    mainnet: bool,
}

impl EthereumSpec {
    pub(crate) fn for_chain(chain_id: u64, fixed: bool) -> Option<Self> {
        match chain_id {
            _ if fixed => None,
            ETH_MAINNET_CHAIN_ID => Some(Self::mainnet()),
            11_155_111 => Some(Self::sepolia()),
            _ => None,
        }
    }

    pub(crate) fn spec_at(&self, timestamp: U256, number: U256) -> MainnetSpecId {
        alloy_evm::spec_by_timestamp_and_block_number(
            self,
            timestamp.saturating_to(),
            number.saturating_to(),
        )
    }

    pub(crate) fn mainnet() -> Self {
        Self {
            inner: EthSpec::mainnet(),
            mainnet: true,
        }
    }

    pub(crate) fn sepolia() -> Self {
        Self {
            inner: EthSpec::sepolia(),
            mainnet: false,
        }
    }
}

impl EthereumHardforks for EthereumSpec {
    fn ethereum_fork_activation(&self, fork: EthereumHardfork) -> ForkCondition {
        let activation = self.inner.ethereum_fork_activation(fork);
        if self.mainnet && fork == EthereumHardfork::Amsterdam && activation == ForkCondition::Never
        {
            return ForkCondition::Timestamp(MAINNET_AMSTERDAM_TIMESTAMP);
        }
        activation
    }
}

impl EthExecutorSpec for EthereumSpec {
    fn deposit_contract_address(&self) -> Option<Address> {
        self.inner.deposit_contract_address()
    }
}

pub(crate) const APERTUM_CHAIN_ID: u64 = 2786;

// Source: avalanchego v1.15.0, graft/subnet-evm/params/hooks_libevm.go:
// https://github.com/ava-labs/avalanchego/blob/v1.15.0/graft/subnet-evm/params/hooks_libevm.go#L33
// (params.InvalidateDelegateUnix). Apertum runs this Subnet-EVM release.
pub(crate) const APERTUM_INVALIDATE_DELEGATE_TIMESTAMP: u64 = 1_754_107_200;
pub(crate) const APERTUM_GRANITE_TIMESTAMP: u64 = 1_763_568_000;
