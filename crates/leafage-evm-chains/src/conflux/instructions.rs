//! `BLOCKHASH` and `BLOBBASEFEE` in eSpace since v3.0.
//!
//! eSpace keeps each epoch's hash in a state slot indexed by the epoch modulo
//! 65536 (CIP-133, `blockhash_from_state` in conflux-rust), and since CIP-645
//! prices the read like a storage read (`gasometer.rs`):
//!
//! * the executing epoch and the 65535 before it: that epoch's hash, for 100
//!   gas within 256 epochs and 2100 beyond. conflux-rust writes the executing
//!   epoch's hash before running its transactions (`before_epoch_execution`);
//! * anything else: zero, for 100 gas.
//!
//! conflux-rust runs `eth_call` at an epoch as the next epoch, whose hash is
//! not written yet, so there the executing epoch reads the hash from 65536
//! epochs earlier; leafage runs a call in the block it is made at.
//!
//! eSpace has no blobs: `BLOBBASEFEE` is zero (`interpreter/mod.rs`).

use revm::bytecode::opcode::{BLOBBASEFEE, BLOCKHASH};
use revm::handler::instructions::EthInstructions;
use revm::interpreter::gas::{BASE, COLD_SLOAD_COST, WARM_STORAGE_READ_COST};
use revm::interpreter::interpreter::EthInterpreter;
use revm::interpreter::interpreter_types::StackTr;
use revm::interpreter::{
    Host, Instruction, InstructionContext, InstructionExecResult, InstructionResult,
};
use revm::primitives::{BLOCK_HASH_HISTORY, U256};

/// The epochs whose hash eSpace keeps in state.
pub const EPOCH_HASH_HISTORY: u64 = 65_536;

/// Replaces Ethereum's `BLOCKHASH` and `BLOBBASEFEE` with eSpace's.
pub fn install_conflux_instructions<H: Host>(
    instructions: &mut EthInstructions<EthInterpreter, H>,
) {
    instructions.insert_instruction(
        BLOCKHASH,
        Instruction::new(blockhash::<H>),
        WARM_STORAGE_READ_COST as u16,
    );
    instructions.insert_instruction(
        BLOBBASEFEE,
        Instruction::new(blob_basefee::<H>),
        BASE as u16,
    );
}

fn blockhash<H: Host + ?Sized>(
    context: InstructionContext<'_, H, EthInterpreter>,
) -> InstructionExecResult {
    let Some([number]) = StackTr::popn::<1>(&mut context.interpreter.stack) else {
        return Err(InstructionResult::StackUnderflow);
    };
    let current = context.host.block_number().saturating_to::<u64>();
    let diff = u64::try_from(number)
        .ok()
        .and_then(|number| Some((number, current.checked_sub(number)?)));
    let source = match diff {
        Some((number, diff)) if diff < EPOCH_HASH_HISTORY => {
            if diff > BLOCK_HASH_HISTORY
                && !context
                    .interpreter
                    .gas
                    .record_regular_cost(COLD_SLOAD_COST - WARM_STORAGE_READ_COST)
            {
                return Err(InstructionResult::OutOfGas);
            }
            Some(number)
        }
        _ => None,
    };
    let hash = match source {
        Some(number) => {
            let hash = context
                .host
                .block_hash(number)
                .ok_or(InstructionResult::FatalExternalError)?;
            U256::from_be_bytes(hash.0)
        }
        None => U256::ZERO,
    };
    if !context.interpreter.stack.push(hash) {
        return Err(InstructionResult::StackOverflow);
    }
    Ok(())
}

fn blob_basefee<H: Host + ?Sized>(
    context: InstructionContext<'_, H, EthInterpreter>,
) -> InstructionExecResult {
    if !context.interpreter.stack.push(U256::ZERO) {
        return Err(InstructionResult::StackOverflow);
    }
    Ok(())
}
