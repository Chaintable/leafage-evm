//! Runs a precompile function on its own, outside an EVM.

use alloy::primitives::Bytes;
use evm2::{
    interpreter::GasTracker,
    precompiles::{PrecompileError, PrecompileHalt, PrecompileResult},
};

/// What a precompile returned or reverted with, and the gas it spent.
#[derive(Debug, PartialEq)]
pub(crate) struct TestOutput {
    pub(crate) gas_used: u64,
    pub(crate) bytes: Bytes,
    pub(crate) reverted: bool,
}

impl TestOutput {
    pub(crate) fn revert(gas_used: u64) -> Self {
        Self {
            gas_used,
            bytes: Bytes::new(),
            reverted: true,
        }
    }
}

pub(crate) fn run_with_gas(
    run: fn(&[u8], &mut GasTracker) -> PrecompileResult,
    input: &[u8],
    gas_limit: u64,
) -> Result<TestOutput, PrecompileHalt> {
    let mut gas = GasTracker::new(gas_limit);
    let (bytes, reverted) = match run(input, &mut gas) {
        Ok(output) => (output.into_bytes(), false),
        Err(PrecompileError::Revert(bytes)) => (bytes, true),
        Err(PrecompileError::Halt(halt)) => return Err(halt),
        Err(err) => panic!("fatal precompile error: {err}"),
    };
    Ok(TestOutput {
        gas_used: gas.spent(),
        bytes,
        reverted,
    })
}
