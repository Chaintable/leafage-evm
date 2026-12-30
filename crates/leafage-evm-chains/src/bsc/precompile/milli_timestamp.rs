//! BEP-706 millisecond block timestamp precompile at `0x70`, active from Jenner.
//!
//! Port of go-bsc `core/vm/contract_milli_timestamp.go`. It returns the executing block's
//! millisecond timestamp (`Header.MilliTimestamp()`, BEP-520: `time * 1000` plus the
//! milliseconds BSC keeps in the header's mix digest) as a 32-byte big-endian word, for a flat
//! 20 gas. Calldata is ignored.
//!
//! The value is block context evm2's `BlockEnv` does not carry, so it travels on
//! [`BscTxEnv::milli_timestamp`](crate::bsc::BscTxEnv::milli_timestamp) and the handler puts it
//! on the EVM. Like go-bsc, a context without it falls back to
//! `time * 1000`: degraded but correct, unlike a near-1970 value.

use crate::bsc::api::BscEvmTypes;
use alloy::primitives::{Bytes, B256, U256};
use evm2::{
    evm::precompile::PrecompileOutput,
    interpreter::{GasTracker, Message},
    precompiles::{Precompile, PrecompileId, PrecompileResult},
    utils::u64_to_address,
    Evm,
};

/// `params.MilliTimestampGas`.
const MILLI_TIMESTAMP_GAS: u64 = 20;

pub(crate) const MILLI_TIMESTAMP_ADDRESS: u64 = 0x70;

/// The static entry of the Jenner set, which keeps `0x70` in the precompile address set (so it is
/// warm, as in go-bsc).
#[allow(non_snake_case)]
pub(crate) const fn MILLI_TIMESTAMP() -> Precompile<BscEvmTypes> {
    Precompile::new(
        u64_to_address(MILLI_TIMESTAMP_ADDRESS),
        PrecompileId::custom("BSC_MILLI_TIMESTAMP"),
        milli_timestamp,
    )
}

/// go-bsc `Header.MilliTimestamp()`: the millisecond part sits in the mix digest.
pub fn header_milli_timestamp(timestamp: u64, mix_digest: B256) -> u64 {
    let milliseconds = U256::from_be_bytes(mix_digest.0).as_limbs()[0];
    timestamp.wrapping_mul(1000).wrapping_add(milliseconds)
}

/// The context-aware `0x70` precompile.
fn milli_timestamp(
    evm: &mut Evm<'_, BscEvmTypes>,
    _message: &Message<BscEvmTypes>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    gas.spend(MILLI_TIMESTAMP_GAS)?;
    let time = evm.block().timestamp.as_limbs()[0];
    let ms = evm
        .ext()
        .milli_timestamp
        .filter(|ms| *ms != 0)
        .unwrap_or_else(|| time.wrapping_mul(1000));
    Ok(PrecompileOutput::new(Bytes::copy_from_slice(
        &U256::from(ms).to_be_bytes::<32>(),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn milliseconds_come_from_the_mix_digest() {
        let mut mix = B256::ZERO;
        mix[30..].copy_from_slice(&750u16.to_be_bytes());
        assert_eq!(
            header_milli_timestamp(1_700_000_000, mix),
            1_700_000_000_750
        );
        assert_eq!(
            header_milli_timestamp(1_700_000_000, B256::ZERO),
            1_700_000_000_000
        );
    }
}
