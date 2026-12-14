/// Tempo block environment with millisecond timestamp support.
///
/// Extends evm2's block environment with `timestamp_millis_part` for the
/// `MILLIS_TIMESTAMP` (0x4F) custom opcode (active pre-T1C only).
///
/// Ported from Tempo writer: crates/primitives/src/block.rs
use alloy::primitives::{uint, U256};

/// The block environment of a Tempo EVM.
pub type TempoBlockEnv = evm2::env::BlockEnvExt<TempoBlockExt>;

/// Tempo fields carried in evm2's block environment extension.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TempoBlockExt {
    /// Milliseconds portion of the timestamp (0-999).
    /// Pipeline does not carry this field; defaults to 0.
    pub timestamp_millis_part: u64,
}

impl TempoBlockExt {
    /// Returns the timestamp in milliseconds.
    /// Used by the `MILLIS_TIMESTAMP` (0x4F) opcode.
    pub fn timestamp_millis(&self, timestamp: U256) -> U256 {
        timestamp
            .saturating_mul(uint!(1000_U256))
            .saturating_add(U256::from(self.timestamp_millis_part))
    }
}
