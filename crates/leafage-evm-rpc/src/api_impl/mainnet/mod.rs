pub mod api;

pub mod evm;

pub(crate) mod trace;

pub(crate) const APERTUM_CHAIN_ID: u64 = 2786;

// Source: avalanchego v1.15.0, graft/subnet-evm/params/hooks_libevm.go:
// https://github.com/ava-labs/avalanchego/blob/v1.15.0/graft/subnet-evm/params/hooks_libevm.go#L33
// (params.InvalidateDelegateUnix). Apertum runs this Subnet-EVM release.
pub(crate) const APERTUM_INVALIDATE_DELEGATE_TIMESTAMP: u64 = 1_754_107_200;
pub(crate) const APERTUM_GRANITE_TIMESTAMP: u64 = 1_763_568_000;
