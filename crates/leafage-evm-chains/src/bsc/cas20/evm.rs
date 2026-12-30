//! Running CAS20 tokens inside evm2.
//!
//! [`StateHost`] implements [`Cas20Host`] over the state of the running EVM, and
//! [`token_precompile`] is the precompile `BscPrecompiles` routes every CAS20 token address to
//! from Jenner on.

use alloy::primitives::{Address, Bytes, Log, B256, U256};
use evm2::{
    evm::precompile::PrecompileOutput,
    interpreter::{GasTracker, Message},
    precompiles::{PrecompileError, PrecompileHalt, PrecompileResult},
    Evm, LoadError,
};

use super::frame::{calldata_gas, Cas20Host, Frame};
use super::{run_token, Outcome};
use crate::bsc::api::BscEvmTypes;

/// [`Cas20Host`] over the live evm2 state.
///
/// evm2 does not warm what it reads, so every access warms the account and the slot itself.
struct StateHost<'a, 'b> {
    evm: &'a mut Evm<'b, BscEvmTypes>,
    fatal: Option<PrecompileError>,
}

/// A slot's value now and at the start of the transaction, and whether it was cold.
struct LoadedSlot {
    current: B256,
    original: B256,
    is_cold: bool,
}

impl StateHost<'_, '_> {
    fn fail(&mut self, err: PrecompileError) {
        if self.fatal.is_none() {
            self.fatal = Some(err);
        }
    }

    /// Whether an accessed account or slot was warm, `None` if its load was skipped.
    fn was_warm(&mut self, was_cold: Result<bool, LoadError>) -> Option<bool> {
        match was_cold {
            Ok(was_cold) => Some(!was_cold),
            Err(LoadError::ColdLoadSkipped) => None,
            Err(LoadError::Database(err)) => {
                self.fail(err.into());
                Some(true)
            }
        }
    }

    /// Loads and warms `slot` and its account, then writes `value` if there is one. With
    /// `skip_cold_load`, a cold slot or account is an error instead of a read.
    fn slot(
        &mut self,
        address: Address,
        slot: B256,
        value: Option<U256>,
        skip_cold_load: bool,
    ) -> Result<LoadedSlot, LoadError> {
        let state = self.evm.state_mut();
        state.account_with_skip(&address, skip_cold_load)?.warm();
        let mut handle = state
            .storage(&address)?
            .into_slot_with_skip(slot.into(), skip_cold_load)?;
        let is_cold = handle.warm();
        let loaded = LoadedSlot {
            current: handle.current().into(),
            original: handle.original().into(),
            is_cold,
        };
        if let Some(value) = value {
            handle.set(value);
        }
        Ok(loaded)
    }
}

impl Cas20Host for StateHost<'_, '_> {
    fn access_account(&mut self, address: Address, skip_cold_load: bool) -> Option<bool> {
        let was_cold = self
            .evm
            .state_mut()
            .account_with_skip(&address, skip_cold_load)
            .map(|mut account| account.warm());
        self.was_warm(was_cold)
    }

    fn code_hash(&mut self, address: Address) -> B256 {
        let code_hash = self.evm.state_mut().account(&address).map(|mut account| {
            account.warm();
            account.get().map(|info| info.code_hash).unwrap_or_default()
        });
        match code_hash {
            Ok(code_hash) => code_hash,
            Err(err) => {
                self.fail(err.into());
                B256::ZERO
            }
        }
    }

    fn access_slot(&mut self, address: Address, slot: B256, skip_cold_load: bool) -> Option<bool> {
        let was_cold = self
            .slot(address, slot, None, skip_cold_load)
            .map(|loaded| loaded.is_cold);
        self.was_warm(was_cold)
    }

    fn state(&mut self, address: Address, slot: B256) -> B256 {
        self.state_and_committed(address, slot).0
    }

    fn state_and_committed(&mut self, address: Address, slot: B256) -> (B256, B256) {
        match self.slot(address, slot, None, false) {
            Ok(loaded) => (loaded.current, loaded.original),
            Err(err) => {
                self.was_warm(Err(err));
                (B256::ZERO, B256::ZERO)
            }
        }
    }

    fn set_state(&mut self, address: Address, slot: B256, value: B256) {
        if let Err(err) = self.slot(address, slot, Some(value.into()), false) {
            self.was_warm(Err(err));
        }
    }

    fn add_log(&mut self, log: Log) {
        self.evm.log(log);
    }
}

/// The precompile every CAS20 token address dispatches to.
pub(crate) fn token_precompile(
    evm: &mut Evm<'_, BscEvmTypes>,
    message: &Message<BscEvmTypes>,
    gas: &mut GasTracker,
) -> PrecompileResult {
    // CALLCODE and DELEGATECALL run the token's code against another account.
    let direct_call = message.destination == message.call_target;
    let input = evm.message_input(message);
    // Copy the input only for a call that can pay for it. The token rejects the calls with a
    // value and those against another account before it reads or charges the input.
    let data = if !direct_call || !message.value.is_zero() {
        Bytes::new()
    } else if calldata_gas(input.len()) > gas.remaining() {
        return Err(PrecompileHalt::OutOfGas.into());
    } else {
        Bytes::copy_from_slice(input)
    };
    let block_time = evm.block().timestamp.as_limbs()[0];
    let chain_id = evm.version().chain_id;
    let mut host = StateHost { evm, fatal: None };
    let mut frame = Frame::new(
        &mut host,
        message.call_target,
        message.caller,
        message.is_static(),
        direct_call,
        message.value,
        gas.remaining(),
        block_time,
        chain_id,
    );
    let outcome = run_token(&mut frame, &data);
    let remaining = frame.gas_remaining();
    let refunded = frame.gas_refunded();
    if let Some(err) = host.fatal {
        return Err(err);
    }
    gas.set_remaining(remaining);
    match outcome {
        Outcome::Return(bytes) => {
            gas.record_refund(refunded);
            Ok(PrecompileOutput::new(bytes.into()))
        }
        Outcome::Revert(bytes) => Err(PrecompileError::Revert(bytes.into())),
        Outcome::OutOfGas => Err(PrecompileHalt::OutOfGas.into()),
    }
}
