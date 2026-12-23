use super::{
    native::{
        is_address_blocklisted, revert_message, transfer_refusal, ERR_BLOCKED_ADDRESS,
        ERR_SELFDESTRUCTED_BALANCE_INCREASED, NATIVE_COIN_CONTROL_ADDRESS,
    },
    opcode::before_call,
    ArcEvmTypes,
};
use crate::arc::{ArcHardfork, ArcHardforkFlags};
use alloy::{
    consensus::Transaction,
    primitives::{Address, TxKind, U256},
};
use evm2::{
    env::TxEnvExt,
    ethereum::{
        self,
        eip7702::{apply_auth_list, AuthRefunds},
        PreparedTx, TxEnvelope,
    },
    evm::{
        handler::{GasSettlement, TxHandlerHooks},
        PrewarmSet,
    },
    interpreter::{GasTracker, InstrStop, MessageResultExt},
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    Evm, EvmFeatures, TxResult,
};

/// Arc-specific transaction validation errors, returned in `HandlerError::External`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArcInvalidTransaction {
    /// The sender, or the recipient of a value transfer, is blocklisted.
    BlockedAddress,
    /// The transaction selfdestructed the block's beneficiary.
    BeneficiarySelfdestructed,
}

impl std::fmt::Display for ArcInvalidTransaction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::BlockedAddress => ERR_BLOCKED_ADDRESS,
            Self::BeneficiarySelfdestructed => ERR_SELFDESTRUCTED_BALANCE_INCREASED,
        })
    }
}

impl std::error::Error for ArcInvalidTransaction {}

impl From<ArcInvalidTransaction> for HandlerError {
    fn from(error: ArcInvalidTransaction) -> Self {
        Self::external(error)
    }
}

/// Arc transaction hooks shared by normal and inspected execution.
struct ArcHooks;

fn check_transaction_blocklist(
    evm: &mut Evm<'_, ArcEvmTypes>,
    caller: Address,
    kind: TxKind,
    value: U256,
    nonce: u64,
) -> HandlerResult<()> {
    if is_address_blocklisted(evm, caller)? {
        return Err(ArcInvalidTransaction::BlockedAddress.into());
    }
    let flags: ArcHardforkFlags = evm.config_spec_id();
    let recipient = match kind {
        TxKind::Call(to) => Some(to),
        TxKind::Create if flags.is_active(ArcHardfork::Zero9) => Some(caller.create(nonce)),
        // Before Zero9 a blocked creation is reverted by its first message instead.
        TxKind::Create => None,
    };
    if let Some(recipient) = recipient {
        if !value.is_zero() && is_address_blocklisted(evm, recipient)? {
            return Err(ArcInvalidTransaction::BlockedAddress.into());
        }
    }
    Ok(())
}

impl TxHandlerHooks<ArcEvmTypes> for ArcHooks {
    // The last hook before evm2 validates the sender's nonce, code and balance, which the
    // blocklist check runs right ahead of.
    fn adjust_intrinsic_gas(
        evm: &mut Evm<'_, ArcEvmTypes>,
        tx: &TxEnvelope,
        intrinsic: &mut u64,
        initial_state_gas: &mut u64,
        floor_gas: &mut u64,
    ) -> HandlerResult<()> {
        // evm2 makes these checks after this hook; they come before the blocklist.
        ethereum::validate_intrinsic_gas(tx.gas_limit(), *intrinsic, *initial_state_gas)?;
        ethereum::validate_floor_gas(tx.gas_limit(), *floor_gas)?;

        let flags: ArcHardforkFlags = evm.config_spec_id();
        let mut warm_addresses = PrewarmSet::new();
        if !flags.is_active(ArcHardfork::Zero8) {
            evm.precompiles().warm_addresses(&mut warm_addresses);
            warm_addresses.warm(&evm.block().beneficiary);
            for item in tx.access_list().into_iter().flat_map(|list| list.iter()) {
                warm_addresses.warm(&item.address);
            }
        }
        let ext = evm.ext_mut();
        ext.intrinsic_gas = *intrinsic;
        ext.floor_gas = *floor_gas;
        ext.selfdestruct_warm_addresses = warm_addresses;
        let sender = ext.sender;

        evm.state_mut()
            .account(&NATIVE_COIN_CONTROL_ADDRESS)?
            .warm();
        check_transaction_blocklist(evm, sender, tx.kind(), tx.value(), tx.nonce())
    }
}

/// Validates a transaction with evm2's `prepare`. The hooks do not receive the sender, so it is
/// handed over in [`super::ArcEvmExt`].
fn prepare<X>(
    req: &mut TxRequest<'_, '_, ArcEvmTypes, X>,
    prepare: impl FnOnce(&mut TxRequest<'_, '_, ArcEvmTypes, X>) -> HandlerResult<PreparedTx>,
) -> HandlerResult<()> {
    req.host.ext_mut().sender = req.tx.signer();
    prepare(req).map(|_| ())
}

/// Executes and settles a prepared transaction of any type, as evm2's `execute_prepared` does,
/// with Arc's checks around its first message.
fn execute<X: Transaction>(
    req: TxRequest<'_, '_, ArcEvmTypes, X>,
    (): (),
) -> HandlerResult<TxResult<ArcEvmTypes>> {
    let evm = req.host;
    let caller = req.tx.signer();
    let tx: &X = req.tx.inner();
    let gas_price = match tx.max_priority_fee_per_gas() {
        Some(max_priority_fee) => ethereum::effective_gas_price(
            U256::from(tx.max_fee_per_gas()),
            U256::from(max_priority_fee),
            evm.block().basefee,
        ),
        None => U256::from(tx.max_fee_per_gas()),
    };
    let (intrinsic_gas, floor_gas) = (evm.ext().intrinsic_gas, evm.ext().floor_gas);
    // Validation has incremented the nonce. The request's own nonce can differ from the state's.
    let sender_nonce = evm.state_mut().account(&caller)?.nonce().saturating_sub(1);

    let chain_id = evm.version().chain_id;
    *evm.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price,
        chain_id: U256::from(chain_id),
        blob_hashes: tx
            .blob_versioned_hashes()
            .unwrap_or_default()
            .iter()
            .copied()
            .map(Into::into)
            .collect(),
        ..TxEnvExt::default()
    };

    let (execution_gas_limit, reservoir) =
        ethereum::initial_gas_and_reservoir(evm.version(), tx.gas_limit(), intrinsic_gas, 0);
    let mut tx_gas =
        GasTracker::new_with_execution_gas_and_reservoir(execution_gas_limit, reservoir);

    // Before the first message, which reads the recipient's code, and outside its checkpoint, so
    // the delegations survive a failed call.
    let mut auth_refunds = AuthRefunds::new(evm.version());
    if let Some(tx) = req.envelope.as_eip7702() {
        apply_auth_list(evm, chain_id, tx.authorizations(), &mut auth_refunds)?;
    }

    let mut frame = ethereum::prepare_initial_frame(
        evm,
        caller,
        sender_nonce,
        tx.kind(),
        tx.input(),
        tx.value(),
        &mut tx_gas,
    )?;
    let create_refusal = match tx.kind() {
        TxKind::Call(_) => {
            before_call(evm, &mut frame.message)?;
            None
        }
        TxKind::Create => transfer_refusal(evm, caller, caller.create(tx.nonce()), tx.value())?,
    };
    let mut result = if let Some(reason) = create_refusal {
        let halted = MessageResultExt {
            stop: InstrStop::Revert,
            gas: GasTracker::new_with_execution_gas_and_reservoir(
                frame.message.gas_limit,
                frame.message.reservoir,
            ),
            output: revert_message(reason),
            ..Default::default()
        };
        let mut result = evm.execute_halted_message(&mut frame.message, halted)?;
        ethereum::settle_initial_frame_gas(&mut tx_gas, &mut result, 0);
        result
    } else {
        ethereum::execute_initial_frame(evm, frame, &mut tx_gas, execution_gas_limit, reservoir)?
    };
    // A creation that Arc refuses or that cannot pay its value does not use up the nonce.
    if tx.kind().is_create() && (create_refusal.is_some() || result.stop == InstrStop::OutOfFunds) {
        evm.state_mut().account(&caller)?.set_nonce(sender_nonce);
    }
    result.gas.set_refunded(
        result
            .gas
            .refunded()
            .saturating_add(i64::try_from(auth_refunds.execution_refund).unwrap_or(i64::MAX)),
    );

    check_beneficiary(evm)?;
    let result = ethereum::default_settle_gas(
        evm,
        GasSettlement {
            caller,
            gas_price,
            gas_limit: tx.gas_limit(),
            floor_gas,
            initial_state_gas: 0,
            result,
        },
    )?;
    // Arc does not burn the base fee: the beneficiary receives it with the tip.
    if evm.feature(EvmFeatures::FEE_CHARGE) {
        let (beneficiary, basefee) = (evm.block().beneficiary, evm.block().basefee);
        let mut account = evm.state_mut().account(&beneficiary)?;
        let base_fee = basefee
            .min(gas_price)
            .saturating_mul(U256::from(result.tx_gas_used()));
        account.set_balance(account.balance().saturating_add(base_fee));
    }
    Ok(result)
}

/// From Zero8 a transaction that selfdestructs the block's beneficiary is invalid, also when no
/// fee is paid.
fn check_beneficiary(evm: &mut Evm<'_, ArcEvmTypes>) -> HandlerResult<()> {
    let flags: ArcHardforkFlags = evm.config_spec_id();
    if !flags.is_active(ArcHardfork::Zero8) {
        return Ok(());
    }
    let beneficiary = evm.block().beneficiary;
    // Avoid a redundant DB load of `beneficiary`: only a loaded account can be selfdestructed.
    let is_loaded = evm
        .state()
        .loaded_accounts()
        .any(|(address, _)| *address == beneficiary);
    if is_loaded && evm.state_mut().account(&beneficiary)?.is_destructed() {
        return Err(ArcInvalidTransaction::BeneficiarySelfdestructed.into());
    }
    Ok(())
}

/// The handlers of every Ethereum transaction type under Arc's rules.
pub fn arc_tx_registry() -> TxRegistry<ArcEvmTypes, TxResult<ArcEvmTypes>> {
    use ethereum::{eip1559, eip2930, eip4844, eip7702, legacy};

    TxRegistry::new()
        .with_handler(
            0,
            TxEnvelope::as_legacy,
            handler(
                |req| prepare(req, legacy::prepare_with_hooks::<ArcEvmTypes, ArcHooks>),
                execute,
            ),
        )
        .with_handler(
            1,
            TxEnvelope::as_eip2930,
            handler(
                |req| prepare(req, eip2930::prepare_with_hooks::<ArcEvmTypes, ArcHooks>),
                execute,
            ),
        )
        .with_handler(
            2,
            TxEnvelope::as_eip1559,
            handler(
                |req| prepare(req, eip1559::prepare_with_hooks::<ArcEvmTypes, ArcHooks>),
                execute,
            ),
        )
        .with_handler(
            3,
            TxEnvelope::as_eip4844,
            handler(
                |req| prepare(req, eip4844::prepare_with_hooks::<ArcEvmTypes, ArcHooks>),
                execute,
            ),
        )
        .with_handler(
            4,
            TxEnvelope::as_eip7702,
            handler(
                |req| prepare(req, eip7702::prepare_with_hooks::<ArcEvmTypes, ArcHooks>),
                execute,
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::{
        native::blocklist_storage_slot,
        test_utils::{
            arc_evm_at, balance, block_env, evm_with, genesis_db, insert_balance, mainnet_flags,
            only_flags, tx, ArcEvm, PRE_ZERO7,
        },
        ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
    };
    use alloy::{
        consensus::{transaction::Recovered, TxLegacy},
        primitives::{keccak256, Bytes},
    };
    use evm2::{evm::InMemoryDB, interpreter::op};

    const CALLER: Address = Address::with_last_byte(1);
    const RECIPIENT: Address = Address::with_last_byte(2);
    const BENEFICIARY: Address = Address::with_last_byte(9);
    const BALANCE: u64 = 10_000_000;

    /// What the RPC entry turns off.
    fn no_fees() -> EvmFeatures {
        EvmFeatures::FEE_CHARGE | EvmFeatures::BALANCE_CHECK | EvmFeatures::BALANCE_TOP_UP
    }

    fn db_with_blocked(blocked: &[Address]) -> InMemoryDB {
        let mut db = genesis_db();
        insert_balance(&mut db, CALLER, BALANCE);
        for address in blocked {
            db.insert_account_storage(
                &NATIVE_COIN_CONTROL_ADDRESS,
                &blocklist_storage_slot(*address),
                &U256::ONE,
            );
        }
        db
    }

    fn value_call(value: U256) -> Recovered<TxEnvelope> {
        let kind = TxKind::Call(RECIPIENT);
        tx(CALLER, kind, value, Bytes::new(), 21_000, 0)
    }

    fn arc_error(error: &HandlerError) -> Option<ArcInvalidTransaction> {
        error.external_ref::<ArcInvalidTransaction>().copied()
    }

    #[test]
    fn transaction_sender_is_always_checked_and_receiver_only_for_nonzero_value() {
        let blocked = Some(ArcInvalidTransaction::BlockedAddress);

        let mut sender_blocked = arc_evm_at(PRE_ZERO7, db_with_blocked(&[CALLER]));
        let error = sender_blocked
            .transact(&value_call(U256::ZERO))
            .unwrap_err();
        assert_eq!(arc_error(&error), blocked);
        assert_eq!(
            ArcInvalidTransaction::BlockedAddress.to_string(),
            ERR_BLOCKED_ADDRESS
        );

        let mut receiver_blocked = arc_evm_at(PRE_ZERO7, db_with_blocked(&[RECIPIENT]));
        assert!(receiver_blocked.transact(&value_call(U256::ZERO)).is_ok());
        let mut receiver_blocked = arc_evm_at(PRE_ZERO7, db_with_blocked(&[RECIPIENT]));
        let error = receiver_blocked
            .transact(&value_call(U256::ONE))
            .unwrap_err();
        assert_eq!(arc_error(&error), blocked);
    }

    #[test]
    fn blocklist_check_comes_after_intrinsic_gas_and_before_the_nonce() {
        let kind = TxKind::Call(RECIPIENT);
        let mut evm = arc_evm_at(PRE_ZERO7, db_with_blocked(&[CALLER]));
        let too_little_gas = tx(CALLER, kind, U256::ZERO, Bytes::new(), 20_999, 7);
        let error = evm.transact(&too_little_gas).unwrap_err();
        assert_eq!(arc_error(&error), None, "{error:?}");
        let wrong_nonce = tx(CALLER, kind, U256::ZERO, Bytes::new(), 21_000, 7);
        let error = evm.transact(&wrong_nonce).unwrap_err();
        assert_eq!(
            arc_error(&error),
            Some(ArcInvalidTransaction::BlockedAddress)
        );
    }

    #[test]
    fn blocklist_reads_are_unmetered_but_warm_the_slots() {
        // NativeCoinControl's query pays for its slot like SLOAD.
        let gas_of_query = |account: Address, value: U256| {
            let mut input = keccak256("isBlocklisted(address)")[..4].to_vec();
            input.extend_from_slice(account.into_word().as_slice());
            let kind = TxKind::Call(NATIVE_COIN_CONTROL_ADDRESS);
            let mut evm = arc_evm_at(PRE_ZERO7, db_with_blocked(&[]));
            let query = tx(CALLER, kind, value, input.into(), 100_000, 0);
            let result = evm.call_tx(&query).unwrap();
            assert!(result.is_success());
            result.total_gas_spent
        };
        let unrelated = Address::with_last_byte(5);
        let cold_minus_warm = 2_000;
        assert_eq!(
            gas_of_query(CALLER, U256::ZERO) + cold_minus_warm,
            gas_of_query(unrelated, U256::ZERO)
        );
        // The recipient is only read when it receives value.
        let recipient = NATIVE_COIN_CONTROL_ADDRESS;
        assert_eq!(
            gas_of_query(recipient, U256::ONE) + cold_minus_warm,
            gas_of_query(recipient, U256::ZERO)
        );

        let mut evm = arc_evm_at(PRE_ZERO7, db_with_blocked(&[]));
        let result = evm.call_tx(&value_call(U256::ONE)).unwrap();
        assert_eq!(result.total_gas_spent, 21_000);
    }

    fn with_gas_price(tx: Recovered<TxEnvelope>, gas_price: u128) -> Recovered<TxEnvelope> {
        tx.map(|tx| match tx {
            TxEnvelope::Legacy(tx) => TxEnvelope::Legacy(TxLegacy { gas_price, ..tx }),
            _ => unreachable!("tests use legacy transactions"),
        })
    }

    fn evm_with_beneficiary(
        timestamp: u64,
        beneficiary: Address,
        disabled_features: EvmFeatures,
    ) -> ArcEvm {
        let mut block = block_env(timestamp);
        block.beneficiary = beneficiary;
        block.basefee = U256::from(7);
        let flags = mainnet_flags(timestamp);
        evm_with(flags, block, disabled_features, db_with_blocked(&[]))
    }

    #[test]
    fn beneficiary_receives_base_fee_and_tip_without_transfer_log() {
        let mut evm = evm_with_beneficiary(PRE_ZERO7, BENEFICIARY, EvmFeatures::empty());
        let tx = with_gas_price(value_call(U256::ZERO), 10);
        let result = evm.transact(&tx).unwrap().commit();
        assert!(result.logs.is_empty());
        assert_eq!(balance(&mut evm, BENEFICIARY), U256::from(10 * 21_000));
        assert_eq!(balance(&mut evm, CALLER), U256::from(BALANCE - 10 * 21_000));
    }

    #[test]
    fn beneficiary_gets_only_the_paid_price_below_the_base_fee() {
        let mut evm = evm_with_beneficiary(PRE_ZERO7, BENEFICIARY, EvmFeatures::BASE_FEE_CHECK);
        let tx = with_gas_price(value_call(U256::ZERO), 5);
        let _ = evm.transact(&tx).unwrap().commit();
        assert_eq!(balance(&mut evm, BENEFICIARY), U256::from(5 * 21_000));
        assert_eq!(balance(&mut evm, CALLER), U256::from(BALANCE - 5 * 21_000));
    }

    #[test]
    fn beneficiary_gets_no_fee_when_fee_charge_is_disabled() {
        for flags in [only_flags(true, false), only_flags(true, true)] {
            let mut block = block_env(1);
            block.beneficiary = BENEFICIARY;
            block.basefee = U256::from(7);
            let mut evm = evm_with(flags, block, no_fees(), db_with_blocked(&[]));
            let tx = with_gas_price(value_call(U256::ZERO), 10);
            let _ = evm.transact(&tx).unwrap().commit();
            assert_eq!(balance(&mut evm, BENEFICIARY), U256::ZERO);
            assert_eq!(balance(&mut evm, CALLER), U256::from(BALANCE));
        }
    }

    #[test]
    fn zero8_rejects_a_beneficiary_selfdestructed_in_this_transaction() {
        // The creation is the beneficiary, and destroys itself in its initcode.
        let beneficiary = CALLER.create(0);
        let mut init_code = vec![op::PUSH20];
        init_code.extend_from_slice(RECIPIENT.as_slice());
        init_code.push(op::SELFDESTRUCT);
        let create = tx(
            CALLER,
            TxKind::Create,
            U256::ONE,
            init_code.into(),
            200_000,
            0,
        );

        for disabled_features in [EvmFeatures::empty(), no_fees()] {
            let activation = ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET;
            let mut before = evm_with_beneficiary(activation - 1, beneficiary, disabled_features);
            let create = with_gas_price(create.clone(), 7);
            assert!(before.transact(&create).unwrap().result().is_success());

            let mut zero8 = evm_with_beneficiary(activation, beneficiary, disabled_features);
            let error = zero8.transact(&create).unwrap_err();
            assert_eq!(
                arc_error(&error),
                Some(ArcInvalidTransaction::BeneficiarySelfdestructed)
            );
            assert_eq!(
                arc_error(&error).unwrap().to_string(),
                ERR_SELFDESTRUCTED_BALANCE_INCREASED
            );
            assert_eq!(balance(&mut zero8, CALLER), U256::from(BALANCE));
            assert_eq!(balance(&mut zero8, RECIPIENT), U256::ZERO);
        }
    }
}
