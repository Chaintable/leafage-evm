//! The reserved T14 account marker. The source address selects the shim; its ERC-1271
//! check uses the execution address, which differs under CALLCODE and DELEGATECALL.
use super::TempoEvmTypes;
use crate::tempo::{
    commitment,
    precompile::{
        self, signature_verifier::SignatureVerifier, LeafageStorageProvider, StorageCtx,
        TempoPrecompileError,
    },
};
use alloy::primitives::{Address, Bytes, FixedBytes};
use alloy::sol_types::{abi::AbiDecoderConfig, SolCall};
use evm2::interpreter::InstrStop;
use evm2::ExecutionError;
use evm2_macros::instruction;
use tempo_contracts::precompiles::configurable_account::IConfigurableAccountShim as Shim;

fn call(account: Address, input: &[u8]) -> precompile::Result<Bytes> {
    StorageCtx.deduct_gas(precompile::input_cost(input.len()))?;
    if input.is_empty() {
        return Ok(Bytes::new());
    }
    let cfg = AbiDecoderConfig::new()
        .memory_limit(precompile::ABI_DECODER_MEMORY_LIMIT)
        .validate(true);
    let malformed = || TempoPrecompileError::Revert(Bytes::new());
    if input.starts_with(&Shim::isValidSignatureCall::SELECTOR) {
        let args = Shim::isValidSignatureCall::abi_decode_with_config(input, cfg)
            .map_err(|_| malformed())?;
        StorageCtx.deduct_gas(precompile::input_cost(32))?;
        let valid = SignatureVerifier::new().verify_configurable_account(
            account,
            args.hash,
            &args.signature,
        )?;
        let magic = if valid {
            Shim::isValidSignatureCall::SELECTOR
        } else {
            [0xff; 4]
        };
        return Ok(
            Shim::isValidSignatureCall::abi_encode_returns(&FixedBytes::<4>::from(magic)).into(),
        );
    }
    if input.starts_with(&Shim::onERC721ReceivedCall::SELECTOR) {
        Shim::onERC721ReceivedCall::abi_decode_with_config(input, cfg).map_err(|_| malformed())?;
        return Ok(
            Shim::onERC721ReceivedCall::abi_encode_returns(&FixedBytes::<4>::from(
                Shim::onERC721ReceivedCall::SELECTOR,
            ))
            .into(),
        );
    }
    Err(malformed())
}

#[instruction(EvmTypes = TempoEvmTypes, dynamic_gas)]
pub(super) fn marker(cx: _) -> Result {
    let spec = cx.state.host().config_spec_id();
    if !spec.is_t14() || cx.state.message().code.original_bytes() != Bytes::from_static(&[0xef]) {
        return Err(InstrStop::OpcodeNotFound);
    }
    // evm2 runs a delegating account's code with the delegate as the code address.
    let source = cx.state.message().code_address;
    match commitment::read(cx.state.host(), source) {
        Ok(value) if value.is_zero() => return Err(InstrStop::OpcodeNotFound),
        Err(error) => return Err(cx.state.fail(error)),
        Ok(_) => {}
    }
    let account = cx.state.message().destination;
    let input = cx.state.input().to_vec();
    let gas_limit = cx.gas.remaining();
    let mut storage =
        LeafageStorageProvider::new(cx.state.host(), cx.gas.tracker_mut(), spec, true);
    let result = StorageCtx::enter(&mut storage, || {
        if precompile::input_cost(input.len()) > gas_limit {
            return Err(TempoPrecompileError::OutOfGas);
        }
        call(account, &input)
    });
    drop(storage);
    let (stop, output) = match result {
        Ok(data) => (InstrStop::Return, data),
        Err(TempoPrecompileError::Revert(data)) => (InstrStop::Revert, data),
        Err(TempoPrecompileError::OutOfGas) => return Err(InstrStop::PrecompileOOG),
        Err(error) => {
            return Err(cx
                .state
                .fail(ExecutionError::Fatal(error.to_string().into())));
        }
    };
    // Native dispatch returns data without charging EVM memory expansion.
    cx.state.memory().resize(0, output.len())?;
    cx.state.memory().set(0, &output);
    let output_len = u32::try_from(output.len()).map_err(|_| InstrStop::MemoryOOG)?;
    cx.state.set_output(0..output_len);
    Err(stop)
}
