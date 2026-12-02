//! The reserved T14 account marker. The source address selects the shim; its ERC-1271
//! check uses the execution address, which differs under CALLCODE and DELEGATECALL.
use super::TempoContext;
use crate::tempo::{
    commitment,
    precompile::{
        self, signature_verifier::SignatureVerifier, LeafageStorageProvider,
        PrecompileStorageProvider, StorageCtx, TempoPrecompileError,
    },
};
use alloy::primitives::{Address, Bytes, FixedBytes};
use alloy::sol_types::{abi::AbiDecoderConfig, SolCall};
use alloy_evm::Database;
use revm::interpreter::{
    interpreter::EthInterpreter, interpreter_types::LoopControl, InstructionContext,
    InstructionResult, InterpreterAction,
};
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

pub(super) fn marker<DB: Database>(
    ctx: InstructionContext<'_, TempoContext<DB>, EthInterpreter>,
) -> Result<(), InstructionResult> {
    let interpreter = ctx.interpreter;
    if interpreter.bytecode.original_byte_slice() != [0xef] {
        return Err(InstructionResult::OpcodeNotFound);
    }
    let source = interpreter
        .input
        .bytecode_address
        .ok_or(InstructionResult::OpcodeNotFound)?;
    let stored = {
        let mut internals = alloy_evm::EvmInternals::from_context(ctx.host);
        // revm keeps the delegating account as the bytecode address; the code runs from its delegate.
        internals
            .load_account_code(source)
            .map(|account| {
                account
                    .data
                    .code()
                    .and_then(|code| code.eip7702_address())
                    .unwrap_or(source)
            })
            .and_then(|source| commitment::read(&mut internals, source))
    };
    match stored {
        Ok(value) if value.is_zero() => return Err(InstructionResult::OpcodeNotFound),
        Err(error) => {
            ctx.host.error = Err(revm::context_interface::ContextError::Custom(
                error.to_string(),
            ));
            return Err(InstructionResult::FatalExternalError);
        }
        Ok(_) => {}
    }
    let gas_limit = interpreter.gas.remaining();
    let chain_id = ctx.host.cfg.chain_id;
    let mut storage = LeafageStorageProvider::new(
        alloy_evm::EvmInternals::from_context(ctx.host),
        gas_limit,
        chain_id,
        true,
    );
    let account = interpreter.input.target_address;
    let result = StorageCtx::enter(&mut storage, || {
        if precompile::input_cost(interpreter.input.input.len()) > gas_limit {
            return Err(TempoPrecompileError::OutOfGas);
        }
        let data = interpreter.input.input.as_bytes_memory(&interpreter.memory);
        call(account, &data)
    });
    if !interpreter.gas.record_regular_cost(storage.gas_used()) {
        return Err(InstructionResult::PrecompileOOG);
    }
    drop(storage);
    let (result, output) = match result {
        Ok(data) => (InstructionResult::Return, data),
        Err(TempoPrecompileError::Revert(data)) => (InstructionResult::Revert, data),
        Err(TempoPrecompileError::OutOfGas) => return Err(InstructionResult::PrecompileOOG),
        Err(error) => {
            ctx.host.error = Err(revm::context_interface::ContextError::Custom(
                error.to_string(),
            ));
            return Err(InstructionResult::FatalExternalError);
        }
    };
    interpreter
        .bytecode
        .set_action(InterpreterAction::new_return(
            result,
            output,
            interpreter.gas,
        ));
    Err(result)
}
