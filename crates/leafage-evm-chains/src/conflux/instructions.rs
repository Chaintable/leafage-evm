//! `BLOCKHASH` in eSpace since v3.0.
//!
//! eSpace keeps each epoch's hash in a state slot indexed by the epoch modulo
//! 65536 (CIP-133, `blockhash_from_state` in conflux-rust), and since CIP-645
//! prices the read like a storage read (`gasometer.rs`):
//!
//! * 1 to 65535 epochs back: that epoch's hash, for 100 gas within 256 epochs
//!   and 2100 beyond;
//! * the executing epoch: what its slot still holds, the hash from 65536
//!   epochs earlier;
//! * anything else: zero, for 100 gas.

use revm::bytecode::opcode::BLOCKHASH;
use revm::handler::instructions::EthInstructions;
use revm::interpreter::gas::{COLD_SLOAD_COST, WARM_STORAGE_READ_COST};
use revm::interpreter::interpreter::EthInterpreter;
use revm::interpreter::interpreter_types::StackTr;
use revm::interpreter::{
    Host, Instruction, InstructionContext, InstructionExecResult, InstructionResult,
};
use revm::primitives::{BLOCK_HASH_HISTORY, U256};

/// The epochs whose hash eSpace keeps in state.
pub const EPOCH_HASH_HISTORY: u64 = 65_536;

/// Replaces Ethereum's `BLOCKHASH` with eSpace's.
pub fn install_conflux_instructions<H: Host>(
    instructions: &mut EthInstructions<EthInterpreter, H>,
) {
    instructions.insert_instruction(
        BLOCKHASH,
        Instruction::new(blockhash::<H>),
        WARM_STORAGE_READ_COST as u16,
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
        Some((_, 0)) => current.checked_sub(EPOCH_HASH_HISTORY),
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
