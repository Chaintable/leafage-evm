//! T7 SSTORE opcode for TIP-1060 storage credits.

use alloy::primitives::{Address, U256};
use evm2::{
    evm::{SLoad, SStore},
    interpreter::{Gas, Host, InstrStop, InterpreterState, MessageResult},
    registry::{HandlerError, HandlerResult},
    version::{GasId, GasParams},
    Evm, EvmFeatures, HostError,
};
use evm2_macros::instruction;

use super::TempoEvmTypes;
use crate::tempo::precompile::{
    storage_credits::{
        account_storage_write, AccountingError, StorageCreditsBackend, TransientState,
        STORAGE_CREDIT_VALUE,
    },
    STORAGE_CREDITS_ADDRESS,
};

/// Storage-credit backend of the SSTORE opcode: the frame's gas and the host state.
struct OpcodeStorageCreditsBackend<'a, 'state, 'host> {
    gas: &'a mut Gas,
    state: &'a mut InterpreterState<'state, 'host, TempoEvmTypes>,
}

fn accounting_error(error: HostError) -> AccountingError {
    match error {
        HostError::Halt(_) => AccountingError::OutOfGas,
        HostError::Execution(_) => AccountingError::Fatal,
    }
}

impl StorageCreditsBackend for OpcodeStorageCreditsBackend<'_, '_, '_> {
    fn gas_params(&self) -> &GasParams {
        self.state.gas_params()
    }

    fn remaining_gas(&self) -> u64 {
        self.gas.remaining()
    }

    fn charge_gas(&mut self, gas: u64) -> core::result::Result<(), AccountingError> {
        self.gas.spend(gas).map_err(|_| AccountingError::OutOfGas)
    }

    fn sload_raw(
        &mut self,
        address: Address,
        key: U256,
        skip_cold: bool,
    ) -> core::result::Result<SLoad, AccountingError> {
        self.state
            .host()
            .load_account(&address, false, false)
            .map_err(accounting_error)?;
        self.state
            .host()
            .sload(&address, &key, skip_cold)
            .map_err(accounting_error)
    }

    fn sstore_raw(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
    ) -> core::result::Result<SStore, AccountingError> {
        self.state
            .host()
            .sstore(&address, &key, &value, false)
            .map_err(|_| AccountingError::Fatal)
    }

    fn tload_raw(&mut self, address: Address, key: U256) -> U256 {
        self.state.host().tload(&address, &key)
    }

    fn tstore_raw(&mut self, address: Address, key: U256, value: U256) {
        self.state.host().tstore(&address, &key, &value);
    }
}

/// Tempo SSTORE: from T7 the TIP-1060 storage-credit accounting runs before
/// the default dynamic gas and refund (writer: crates/evm/src/instructions.rs `sstore`).
#[instruction(EvmTypes = TempoEvmTypes, dynamic_gas)]
pub(super) fn sstore(cx: _, [key, value]: [Word]) -> Result {
    if cx.state.is_static() {
        return Err(InstrStop::StateChangeDuringStaticCall);
    }

    let is_eip2200 = cx.state.feature(EvmFeatures::EIP2200);
    if is_eip2200 && cx.gas.remaining() <= cx.state.gas_params().get(GasId::CallStipend) {
        return Err(InstrStop::ReentrancySentryOOG);
    }

    cx.gas
        .spend(cx.state.gas_params().get(GasId::SstoreStatic))?;

    let skip_cold_load = cx.state.feature(EvmFeatures::EIP2929)
        && cx.gas.remaining() < cx.state.gas_params().get(GasId::ColdStorageAdditionalCost);
    let destination = cx.state.message().destination;
    let state_load = cx
        .state
        .host()
        .sstore(&destination, key, value, skip_cold_load)
        .map_err(|error| cx.state.fail(error))?;

    if cx.state.host().config_spec_id().is_t7() {
        account_storage_write(
            &mut OpcodeStorageCreditsBackend {
                gas: cx.gas,
                state: cx.state,
            },
            destination,
            None,
            &state_load,
        )
        .map_err(|error| match error {
            AccountingError::OutOfGas => InstrStop::OutOfGas,
            AccountingError::Fatal => cx.state.fail(evm2::ExecutionError::Fatal(
                "invalid storage credits state".into(),
            )),
        })?;
    }

    cx.gas.spend(
        cx.state
            .gas_params()
            .sstore_dynamic_gas(is_eip2200, &state_load),
    )?;

    cx.gas
        .record_refund(cx.state.gas_params().sstore_refund(is_eip2200, &state_load));
    Ok(())
}

/// Settles successful transaction Refund-mode creations against persistent credits.
pub(crate) fn apply_refund(
    evm: &mut Evm<'_, TempoEvmTypes>,
    result: &mut MessageResult<TempoEvmTypes>,
) -> HandlerResult<()> {
    // Take the transaction-local storage-credit slots before settling them.
    let transient_entries = evm
        .state_mut()
        .take_transient_storage(&STORAGE_CREDITS_ADDRESS);

    let mut settled_total = 0u64;
    for (key, word) in transient_entries {
        let state = TransientState::try_from(word)
            .map_err(|error| HandlerError::Fatal(error.to_string().into()))?;
        if state.pending_refunds == 0 {
            continue;
        }

        let old_word = Host::sload(evm, &STORAGE_CREDITS_ADDRESS, &key, false)
            .map_err(host_error)?
            .value;
        let balance = u64::try_from(old_word)
            .map_err(|_| HandlerError::Fatal("invalid storage credit balance".into()))?;
        let settled = state.pending_refunds.min(balance);
        if settled == 0 {
            continue;
        }

        Host::sstore(
            evm,
            &STORAGE_CREDITS_ADDRESS,
            &key,
            &U256::from(balance - settled),
            false,
        )
        .map_err(host_error)?;
        settled_total = settled_total.saturating_add(settled);
    }

    result.gas.record_refund(
        settled_total
            .saturating_mul(STORAGE_CREDIT_VALUE)
            .min(i64::MAX as u64) as i64,
    );
    Ok(())
}

fn host_error(error: HostError) -> HandlerError {
    match error {
        HostError::Execution(error) => error.into(),
        HostError::Halt(stop) => HandlerError::Fatal(format!("{stop:?}").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_evm::EvmEnv;
    use revm::{
        bytecode::Bytecode,
        context::{BlockEnv, CfgEnv, TxEnv},
        database::{in_memory_db::CacheDB, EmptyDB},
        inspector::NoOpInspector,
        primitives::{Address, TxKind, U256},
        state::AccountInfo,
        ExecuteEvm,
    };

    use crate::tempo::{
        hardfork::TempoHardfork,
        precompile::{
            storage_credits::StorageCredits, storage_types::StorageKey, PATH_USD_ADDRESS,
        },
        tx::TempoTxEnv,
    };

    const T7_TIMESTAMP: u64 = 1_783_605_600;

    fn env() -> EvmEnv<TempoHardfork> {
        let mut cfg = CfgEnv::new_with_spec(TempoHardfork::T7);
        cfg.chain_id = 4217;
        cfg.disable_balance_check = true;
        cfg.disable_eip3607 = true;
        cfg.disable_block_gas_limit = true;
        cfg.disable_base_fee = true;
        let mut block = BlockEnv::default();
        block.timestamp = U256::from(T7_TIMESTAMP);
        block.gas_limit = 10_000_000;
        EvmEnv::new(cfg, block)
    }

    fn tx(contract: Address) -> TempoTxEnv {
        TempoTxEnv {
            base: TxEnv {
                caller: Address::with_last_byte(0xaa),
                kind: TxKind::Call(contract),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                ..Default::default()
            },
            tempo_fields: None,
            resolved_fee_token: None,
            tx_hash: revm::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
        }
    }

    fn db_with_contract(
        bytecode: Bytecode,
        contract: Address,
        initial_slot: U256,
        credit_balance: u64,
    ) -> CacheDB<EmptyDB> {
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(
            contract,
            AccountInfo {
                code_hash: bytecode.hash_slow(),
                code: Some(bytecode),
                ..Default::default()
            },
        );
        if !initial_slot.is_zero() {
            db.insert_account_storage(contract, U256::ZERO, initial_slot)
                .unwrap();
        }
        if credit_balance > 0 {
            db.insert_account_storage(
                STORAGE_CREDITS_ADDRESS,
                StorageCredits::slot(contract),
                U256::from(credit_balance),
            )
            .unwrap();
        }
        db
    }

    #[test]
    fn opcode_clear_mints_persistent_credit() {
        let contract = Address::with_last_byte(0xcc);
        // PUSH1 0 (value), PUSH1 0 (slot), SSTORE, STOP.
        let bytecode = Bytecode::new_legacy(vec![0x60, 0, 0x60, 0, 0x55, 0].into());
        let db = db_with_contract(bytecode, contract, U256::ONE, 0);
        let mut evm = TempoEvm::new(env(), db, NoOpInspector, false);

        let result = evm.transact(tx(contract)).unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);
        let credit_slot = result.state[&STORAGE_CREDITS_ADDRESS]
            .storage
            .get(&StorageCredits::slot(contract))
            .unwrap();
        assert_eq!(credit_slot.present_value, U256::ONE);
    }

    #[test]
    fn refund_mode_settles_credit_without_refund_cap() {
        let contract = Address::with_last_byte(0xcd);
        // PUSH1 1 (value), PUSH1 0 (slot), SSTORE, STOP.
        let bytecode = Bytecode::new_legacy(vec![0x60, 1, 0x60, 0, 0x55, 0].into());
        let db = db_with_contract(bytecode, contract, U256::ZERO, 1);
        let mut evm = TempoEvm::new(env(), db, NoOpInspector, false);

        let result = evm.transact(tx(contract)).unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);
        let credit_slot = result.state[&STORAGE_CREDITS_ADDRESS]
            .storage
            .get(&StorageCredits::slot(contract))
            .unwrap();
        assert_eq!(credit_slot.present_value, U256::ZERO);
        assert_eq!(
            result.result.gas().inner_refunded(),
            STORAGE_CREDIT_VALUE,
            "T7 storage-credit refund must not be capped to one fifth of spent gas"
        );
    }

    fn transfer_result(token: Address) -> revm::context_interface::result::ResultAndState {
        let sender = Address::with_last_byte(0xaa);
        let recipient = Address::with_last_byte(0xbb);
        let amount = U256::from(1_000);
        let marker = Bytecode::new_legacy(vec![0xef].into());
        let mut db = CacheDB::new(EmptyDB::default());
        db.insert_account_info(
            token,
            AccountInfo {
                code_hash: marker.hash_slow(),
                code: Some(marker),
                nonce: 1,
                ..Default::default()
            },
        );
        db.insert_account_storage(token, U256::from(7), U256::ONE << 160)
            .unwrap();
        db.insert_account_storage(token, U256::from(8), amount + U256::ONE)
            .unwrap();
        db.insert_account_storage(token, sender.mapping_slot(U256::from(9)), amount)
            .unwrap();
        db.insert_account_storage(token, recipient.mapping_slot(U256::from(9)), U256::ONE)
            .unwrap();

        let mut calldata = vec![0xa9, 0x05, 0x9c, 0xbb];
        let mut recipient_word = [0u8; 32];
        recipient_word[12..].copy_from_slice(recipient.as_slice());
        calldata.extend_from_slice(&recipient_word);
        calldata.extend_from_slice(&amount.to_be_bytes::<32>());
        let tx = TempoTxEnv {
            base: TxEnv {
                caller: sender,
                kind: TxKind::Call(token),
                gas_limit: 10_000_000,
                chain_id: Some(4217),
                data: calldata.into(),
                ..Default::default()
            },
            tempo_fields: None,
            resolved_fee_token: None,
            tx_hash: revm::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
        };
        TempoEvm::new(env(), db, NoOpInspector, false)
            .transact(tx)
            .unwrap()
    }

    #[test]
    fn precompile_clear_mints_credit_for_non_fee_token() {
        let token = Address::new({
            let mut bytes = [0u8; 20];
            bytes.copy_from_slice(PATH_USD_ADDRESS.as_slice());
            bytes[19] = 1;
            bytes
        });
        let result = transfer_result(token);
        assert!(result.result.is_success(), "{:?}", result.result);
        let credit = &result.state[&STORAGE_CREDITS_ADDRESS].storage[&StorageCredits::slot(token)];
        assert_eq!(credit.present_value, U256::ONE);
    }

    /// RPC simulations never collect fees, so writer never marks the fee payer's
    /// balance slot as non-creditable and its clear mints like any other slot.
    #[test]
    fn fee_payer_balance_clear_mints_credit_in_simulation() {
        let result = transfer_result(PATH_USD_ADDRESS);
        assert!(result.result.is_success(), "{:?}", result.result);
        let credit = &result.state[&STORAGE_CREDITS_ADDRESS].storage
            [&StorageCredits::slot(PATH_USD_ADDRESS)];
        assert_eq!(credit.present_value, U256::ONE);
    }
}
