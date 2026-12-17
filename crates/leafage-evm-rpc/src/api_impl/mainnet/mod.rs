pub mod api;

pub mod evm;

pub(crate) mod trace;

pub(crate) const APERTUM_CHAIN_ID: u64 = 2786;

/// Apertum's official RPC reports this base fee for its genesis block even
/// though the genesis header stored in Pipeline omits the field.
pub(crate) const APERTUM_GENESIS_BASE_FEE: u64 = 25_000_000_000;

pub(crate) fn apertum_genesis_base_fee(chain_id: u64, block_number: u64) -> Option<u64> {
    (chain_id == APERTUM_CHAIN_ID && block_number == 0).then_some(APERTUM_GENESIS_BASE_FEE)
}

// Source: avalanchego v1.15.0, graft/subnet-evm/params/hooks_libevm.go:
// https://github.com/ava-labs/avalanchego/blob/v1.15.0/graft/subnet-evm/params/hooks_libevm.go#L33
// (params.InvalidateDelegateUnix). Apertum runs this Subnet-EVM release.
pub(crate) const APERTUM_INVALIDATE_DELEGATE_TIMESTAMP: u64 = 1_754_107_200;
pub(crate) const APERTUM_GRANITE_TIMESTAMP: u64 = 1_763_568_000;

#[cfg(test)]
mod tests {
    use super::{apertum_genesis_base_fee, APERTUM_GENESIS_BASE_FEE};

    #[test]
    fn genesis_base_fee_is_only_reported_for_apertum() {
        assert_eq!(
            apertum_genesis_base_fee(2786, 0),
            Some(APERTUM_GENESIS_BASE_FEE)
        );
        assert_eq!(apertum_genesis_base_fee(1, 0), None);
        assert_eq!(apertum_genesis_base_fee(2786, 1), None);
    }
}
