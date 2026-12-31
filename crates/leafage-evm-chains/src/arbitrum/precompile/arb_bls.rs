use super::util::decode_revert;
use super::ArbPrecompileInput;
use crate::arbitrum::host::ArbHost;
use crate::arbitrum::precompile::result::PrecompileResult;

pub(super) struct ArbBls;

impl ArbBls {
    pub(super) fn run<H: ArbHost>(input: ArbPrecompileInput<'_, H>) -> PrecompileResult {
        decode_revert(input.gas, "unknown Arbitrum precompile selector")
    }
}
