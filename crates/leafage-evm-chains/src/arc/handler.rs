use super::{
    evm::{ArcContext, ArcEvm},
    native::{
        blocklist_storage_slot, is_blocklisted_status, ERR_BLOCKED_ADDRESS,
        ERR_SELFDESTRUCTED_BALANCE_INCREASED, NATIVE_COIN_CONTROL_ADDRESS,
    },
    ArcHardfork, ArcHardforkFlags,
};
use alloy_evm::Database;
use leafage_evm_types::{Address, U256};
use revm::{
    context::{
        result::{EVMError, HaltReason, InvalidTransaction},
        Block, Cfg, ContextTr, JournalTr, Transaction,
    },
    handler::{EthFrame, EvmTr, FrameTr, Handler, MainnetHandler},
    inspector::{Inspector, InspectorHandler},
    interpreter::{interpreter::EthInterpreter, InitialAndFloorGas},
    primitives::TxKind,
};

/// Arc transaction handler shared by normal and inspected execution.
pub struct ArcHandler<DB: revm::Database, I> {
    mainnet: MainnetHandler<ArcEvm<DB, I>, EVMError<DB::Error>, EthFrame>,
    hardfork_flags: ArcHardforkFlags,
}

impl<DB: Database, I> ArcHandler<DB, I> {
    pub fn new(hardfork_flags: ArcHardforkFlags) -> Self {
        Self {
            mainnet: MainnetHandler::default(),
            hardfork_flags,
        }
    }

    fn is_address_blocklisted(
        &self,
        evm: &mut ArcEvm<DB, I>,
        address: Address,
    ) -> Result<bool, EVMError<DB::Error>> {
        let state_load = evm
            .ctx_mut()
            .journal_mut()
            .sload(NATIVE_COIN_CONTROL_ADDRESS, blocklist_storage_slot(address))?;
        Ok(is_blocklisted_status(state_load.data))
    }

    fn check_transaction_blocklist(
        &self,
        evm: &mut ArcEvm<DB, I>,
        caller: Address,
        kind: TxKind,
        value: U256,
        nonce: u64,
    ) -> Result<(), EVMError<DB::Error>> {
        if self.is_address_blocklisted(evm, caller)? {
            return Err(InvalidTransaction::Str(ERR_BLOCKED_ADDRESS.into()).into());
        }
        let recipient = match kind {
            TxKind::Call(to) => Some(to),
            TxKind::Create if self.hardfork_flags.is_active(ArcHardfork::Zero9) => {
                Some(caller.create(nonce))
            }
            // Before Zero9 a blocked creation is reverted at frame init instead.
            TxKind::Create => None,
        };
        if let Some(recipient) = recipient {
            if !value.is_zero() && self.is_address_blocklisted(evm, recipient)? {
                return Err(InvalidTransaction::Str(ERR_BLOCKED_ADDRESS.into()).into());
            }
        }
        Ok(())
    }
}

impl<DB: Database, I> Handler for ArcHandler<DB, I> {
    type Evm = ArcEvm<DB, I>;
    type Error = EVMError<DB::Error>;
    type HaltReason = HaltReason;

    // revm 43 validates against state and deducts the caller in `validate`, before
    // `pre_execution`; the blocklist check keeps running right ahead of it, as it did
    // at the start of the old `pre_execution`.
    fn validate_against_state_and_deduct_caller(
        &self,
        evm: &mut Self::Evm,
        init_and_floor_gas: &mut InitialAndFloorGas,
    ) -> Result<(), Self::Error> {
        let (caller, kind, value, nonce) = {
            let ctx = evm.ctx();
            let tx = ctx.tx();
            (tx.caller(), tx.kind(), tx.value(), tx.nonce())
        };

        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)?;
        self.check_transaction_blocklist(evm, caller, kind, value, nonce)?;
        self.mainnet
            .validate_against_state_and_deduct_caller(evm, init_and_floor_gas)
    }

    fn reward_beneficiary(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
    ) -> Result<(), Self::Error> {
        let (beneficiary, effective_gas_price) = {
            let ctx = evm.ctx();
            let basefee = ctx.block().basefee() as u128;
            (
                ctx.block().beneficiary(),
                ctx.tx().effective_gas_price(basefee),
            )
        };
        // Exclude reservoir gas (EIP-8037) like upstream; it is zero before Amsterdam.
        let gas = exec_result.gas();
        let effective_used = gas.used().saturating_sub(gas.reservoir());
        let total_fee = U256::from(effective_gas_price) * U256::from(effective_used);

        // The caller was never charged, so there is no fee to credit. Avoid a
        // redundant DB load of `beneficiary`: an account can only be marked
        // selfdestructed during this transaction if it is already present in
        // `journaled_state.state`.
        if evm.ctx().cfg().is_fee_charge_disabled() {
            if self.hardfork_flags.is_active(ArcHardfork::Zero8)
                && evm
                    .ctx()
                    .journaled_state
                    .state
                    .get(&beneficiary)
                    .is_some_and(|account| account.is_selfdestructed())
            {
                return Err(
                    InvalidTransaction::Str(ERR_SELFDESTRUCTED_BALANCE_INCREASED.into()).into(),
                );
            }
            return Ok(());
        }

        if self.hardfork_flags.is_active(ArcHardfork::Zero8) {
            let account = evm.ctx_mut().journal_mut().load_account(beneficiary)?;
            if account.is_selfdestructed() {
                return Err(
                    InvalidTransaction::Str(ERR_SELFDESTRUCTED_BALANCE_INCREASED.into()).into(),
                );
            }
        }

        evm.ctx_mut()
            .journal_mut()
            .balance_incr(beneficiary, total_fee)
            .map_err(Into::into)
    }
}

impl<DB, I> InspectorHandler for ArcHandler<DB, I>
where
    DB: Database,
    I: Inspector<ArcContext<DB>, EthInterpreter>,
{
    type IT = EthInterpreter;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::{
        ArcChainConfig, ArcEvmFactory, ArcForkActivation, ArcHardforkSchedule, ARC_MAINNET_CHAIN_ID,
    };
    use alloy::primitives::{Address, B256};
    use alloy_evm::EvmEnv;
    use leafage_evm_types::{BlockEnv, CfgEnv, MainnetSpecId};
    use revm::{
        context::{ContextSetters, TxEnv},
        database::InMemoryDB,
        handler::FrameResult,
        inspector::NoOpInspector,
        interpreter::{CallOutcome, Gas, InstructionResult, InterpreterResult},
        state::AccountInfo,
    };

    fn env(beneficiary: Address) -> EvmEnv<MainnetSpecId> {
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
        cfg.chain_id = ARC_MAINNET_CHAIN_ID;
        EvmEnv::new(
            cfg,
            BlockEnv {
                beneficiary,
                number: U256::ONE,
                timestamp: U256::ONE,
                gas_limit: 30_000_000,
                basefee: 7,
                prevrandao: Some(B256::ZERO),
                ..Default::default()
            },
        )
    }

    fn evm_with_balance(caller: Address, balance: U256) -> ArcEvm<InMemoryDB, NoOpInspector> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance,
                ..Default::default()
            },
        );
        ArcEvmFactory::new(ArcChainConfig::mainnet())
            .create(env(Address::with_last_byte(9)), db, NoOpInspector {})
            .unwrap()
    }

    fn value_call(caller: Address, to: Address, value: U256) -> TxEnv {
        TxEnv {
            caller,
            kind: TxKind::Call(to),
            value,
            gas_limit: 21_000,
            gas_price: 10,
            chain_id: Some(ARC_MAINNET_CHAIN_ID),
            ..Default::default()
        }
    }

    fn blocklist(evm: &mut ArcEvm<InMemoryDB, NoOpInspector>, address: Address) {
        evm.ctx_mut()
            .journal_mut()
            .load_account(NATIVE_COIN_CONTROL_ADDRESS)
            .unwrap();
        evm.ctx_mut()
            .journal_mut()
            .sstore(
                NATIVE_COIN_CONTROL_ADDRESS,
                blocklist_storage_slot(address),
                U256::ONE,
            )
            .unwrap();
    }

    fn hardfork_flags(zero7: bool, zero8: bool) -> ArcHardforkFlags {
        let activation = |active| {
            if active {
                ArcForkActivation::Block(0)
            } else {
                ArcForkActivation::Never
            }
        };
        ArcHardforkSchedule::new(
            ArcForkActivation::Never,
            ArcForkActivation::Never,
            ArcForkActivation::Never,
            ArcForkActivation::Never,
            activation(zero7),
            activation(zero8),
            ArcForkActivation::Never,
        )
        .flags_at(0, 0)
    }

    #[test]
    fn transaction_sender_is_always_checked_and_receiver_only_for_nonzero_value() {
        let caller = Address::with_last_byte(1);
        let recipient = Address::with_last_byte(2);
        let flags = ArcChainConfig::mainnet().execution_spec_at(1, 1).arc_flags;

        let mut sender_blocked = evm_with_balance(caller, U256::from(1_000_000));
        blocklist(&mut sender_blocked, caller);
        sender_blocked
            .ctx_mut()
            .set_tx(value_call(caller, recipient, U256::ZERO));
        let err = ArcHandler::new(flags)
            .validate(&mut sender_blocked)
            .unwrap_err();
        assert!(matches!(
            err,
            EVMError::Transaction(InvalidTransaction::Str(message))
                if message == ERR_BLOCKED_ADDRESS
        ));

        let mut zero_value = evm_with_balance(caller, U256::from(1_000_000));
        blocklist(&mut zero_value, recipient);
        zero_value
            .ctx_mut()
            .set_tx(value_call(caller, recipient, U256::ZERO));
        assert!(ArcHandler::new(flags).validate(&mut zero_value).is_ok());

        let mut receiver_blocked = evm_with_balance(caller, U256::from(1_000_000));
        blocklist(&mut receiver_blocked, recipient);
        receiver_blocked
            .ctx_mut()
            .set_tx(value_call(caller, recipient, U256::ONE));
        assert!(matches!(
            ArcHandler::new(flags).validate(&mut receiver_blocked),
            Err(EVMError::Transaction(InvalidTransaction::Str(message)))
                if message == ERR_BLOCKED_ADDRESS
        ));
    }

    #[test]
    fn blocklist_reads_are_unmetered_but_warm_the_slots() {
        let caller = Address::with_last_byte(1);
        let recipient = Address::with_last_byte(2);
        let flags = ArcChainConfig::mainnet().execution_spec_at(1, 1).arc_flags;
        let mut evm = evm_with_balance(caller, U256::from(1_000_000));
        evm.ctx_mut()
            .set_tx(value_call(caller, recipient, U256::ONE));

        let intrinsic = ArcHandler::new(flags).validate(&mut evm).unwrap();
        assert_eq!(intrinsic.initial_total_gas(), 21_000);

        assert!(
            !evm.ctx_mut()
                .journal_mut()
                .sload(NATIVE_COIN_CONTROL_ADDRESS, blocklist_storage_slot(caller),)
                .unwrap()
                .is_cold
        );
        assert!(
            !evm.ctx_mut()
                .journal_mut()
                .sload(
                    NATIVE_COIN_CONTROL_ADDRESS,
                    blocklist_storage_slot(recipient),
                )
                .unwrap()
                .is_cold
        );
    }

    #[test]
    fn beneficiary_receives_base_fee_and_tip_without_transfer_log() {
        let caller = Address::with_last_byte(1);
        let beneficiary = Address::with_last_byte(9);
        let flags = ArcChainConfig::mainnet().execution_spec_at(1, 1).arc_flags;
        let mut evm = evm_with_balance(caller, U256::from(1_000_000));
        evm.ctx_mut().block.beneficiary = beneficiary;
        evm.ctx_mut()
            .set_tx(value_call(caller, Address::with_last_byte(2), U256::ZERO));
        let mut result = FrameResult::Call(CallOutcome::new(
            InterpreterResult::new(
                InstructionResult::Return,
                Default::default(),
                Gas::new_spent_with_reservoir(21_000, 0),
            ),
            0..0,
        ));

        ArcHandler::new(flags)
            .reward_beneficiary(&mut evm, &mut result)
            .unwrap();

        assert_eq!(
            evm.ctx_mut()
                .journal_mut()
                .load_account(beneficiary)
                .unwrap()
                .info
                .balance,
            U256::from(10 * 21_000)
        );
        assert!(evm.ctx().journaled_state.logs.is_empty());
    }

    #[test]
    fn beneficiary_gets_no_fee_when_fee_charge_is_disabled() {
        let caller = Address::with_last_byte(1);
        let beneficiary = Address::with_last_byte(9);
        for flags in [hardfork_flags(true, false), hardfork_flags(true, true)] {
            let mut evm = evm_with_balance(caller, U256::from(1_000_000));
            evm.ctx_mut().cfg.disable_fee_charge = true;
            evm.ctx_mut()
                .set_tx(value_call(caller, Address::with_last_byte(2), U256::ZERO));
            let mut result = FrameResult::Call(CallOutcome::new(
                InterpreterResult::new(
                    InstructionResult::Return,
                    Default::default(),
                    Gas::new_spent_with_reservoir(21_000, 0),
                ),
                0..0,
            ));

            ArcHandler::new(flags)
                .reward_beneficiary(&mut evm, &mut result)
                .unwrap();

            let account = evm
                .ctx_mut()
                .journal_mut()
                .load_account(beneficiary)
                .unwrap();
            assert_eq!(account.info.balance, U256::ZERO);
        }
    }

    #[test]
    fn zero8_rejects_reward_for_beneficiary_selfdestructed_in_this_transaction() {
        for disable_fee_charge in [false, true] {
            assert_zero8_rejects_selfdestructed_beneficiary(disable_fee_charge);
        }
    }

    fn assert_zero8_rejects_selfdestructed_beneficiary(disable_fee_charge: bool) {
        let caller = Address::with_last_byte(1);
        let beneficiary = Address::with_last_byte(9);
        let mut evm = evm_with_balance(caller, U256::from(1_000_000));
        evm.ctx_mut().cfg.disable_fee_charge = disable_fee_charge;
        evm.ctx_mut().block.beneficiary = beneficiary;
        evm.ctx_mut()
            .set_tx(value_call(caller, Address::with_last_byte(2), U256::ZERO));
        evm.ctx_mut()
            .journal_mut()
            .load_account(beneficiary)
            .unwrap();
        evm.ctx_mut()
            .journaled_state
            .state
            .get_mut(&beneficiary)
            .unwrap()
            .mark_selfdestruct();
        let initial_balance = evm
            .ctx_mut()
            .journal_mut()
            .load_account(beneficiary)
            .unwrap()
            .info
            .balance;
        let mut result = FrameResult::Call(CallOutcome::new(
            InterpreterResult::new(
                InstructionResult::Return,
                Default::default(),
                Gas::new_spent_with_reservoir(21_000, 0),
            ),
            0..0,
        ));

        let error = ArcHandler::new(hardfork_flags(false, true))
            .reward_beneficiary(&mut evm, &mut result)
            .unwrap_err();

        assert!(matches!(
            error,
            EVMError::Transaction(InvalidTransaction::Str(message))
                if message == ERR_SELFDESTRUCTED_BALANCE_INCREASED
        ));
        assert_eq!(
            evm.ctx_mut()
                .journal_mut()
                .load_account(beneficiary)
                .unwrap()
                .info
                .balance,
            initial_balance
        );
    }

    #[test]
    fn beneficiary_selfdestruct_check_is_gated_only_by_zero8() {
        let caller = Address::with_last_byte(1);
        let beneficiary = Address::with_last_byte(9);

        for flags in [hardfork_flags(false, false), hardfork_flags(true, false)] {
            let mut evm = evm_with_balance(caller, U256::from(1_000_000));
            evm.ctx_mut().block.beneficiary = beneficiary;
            evm.ctx_mut()
                .set_tx(value_call(caller, Address::with_last_byte(2), U256::ZERO));
            evm.ctx_mut()
                .journal_mut()
                .load_account(beneficiary)
                .unwrap();
            evm.ctx_mut()
                .journaled_state
                .state
                .get_mut(&beneficiary)
                .unwrap()
                .mark_selfdestruct();
            let mut result = FrameResult::Call(CallOutcome::new(
                InterpreterResult::new(
                    InstructionResult::Return,
                    Default::default(),
                    Gas::new_spent_with_reservoir(21_000, 0),
                ),
                0..0,
            ));

            ArcHandler::new(flags)
                .reward_beneficiary(&mut evm, &mut result)
                .unwrap();

            assert_eq!(
                evm.ctx_mut()
                    .journal_mut()
                    .load_account(beneficiary)
                    .unwrap()
                    .info
                    .balance,
                U256::from(10 * 21_000)
            );
        }
    }
}
