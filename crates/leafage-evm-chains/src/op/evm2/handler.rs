//! Transaction handler registry for OP Stack (`0x00..=0x04` + `0x7E` Deposit)
//! and OP Mainnet pre-Bedrock (`l2geth` OVM 2.0 Istanbul and Berlin) on `evm2`.

use super::{
    l1block::{operator_fee_refund_for_gas, prepare_tx_l1_block_info},
    legacy::check_top_level_legacy_whitelist,
    tx::{OpDepositTx, OpTxEnvelope, DEPOSIT_TX_TYPE},
    OpEvm2Precompiles, OpEvm2Spec, OpEvmExt, OpEvmTypes, OpInvalidTransaction, OpTxResultExt,
};
use alloy::{
    consensus::{transaction::TxEip4844Variant, Transaction as _, TxEip1559, TxEip2930, TxLegacy},
    eips::eip4844::DATA_GAS_PER_BLOB,
    primitives::{Address, U256},
};
use evm2::{
    config::ExecutionConfig,
    env::{BlockEnvExt, TxEnvExt},
    ethereum::{
        self, eip1559, eip2930, eip4844, eip7702, legacy, LazyTxEip7702, PreparedTx, TxEnvelope,
    },
    evm::{
        handler::{GasSettlement, TxHandlerHooks},
        DbResult, DynDatabase, StateCheckpoint,
    },
    interpreter::{GasTracker, InstrStop, MessageResultExt},
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    version::GasId,
    Evm, EvmFeatures, SpecId, TxResult, TxResultExt,
};
use leafage_evm_types::OpSpecId;
use op_revm::constants::{BASE_FEE_RECIPIENT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT};

/// Builds a configured [`Evm<OpEvmTypes>`] instance.
///
/// Captures `BALANCE_CHECK` on [`OpEvmExt::enforce_balance_check`] and clears
/// `BALANCE_CHECK | BALANCE_TOP_UP` on the inner [`ExecutionConfig`] so [`OpHooks`]
/// and `execute_deposit` own all sender balance, overflow, and fee accounting with
/// exact `op-revm` precedence.
pub fn new_op_evm<'a>(
    spec: OpEvm2Spec,
    config: ExecutionConfig<OpEvmTypes>,
    block_env: BlockEnvExt,
    registry: TxRegistry<OpEvmTypes, TxResult<OpEvmTypes>>,
    db: impl DynDatabase + 'a,
    precompiles: OpEvm2Precompiles,
) -> Evm<'a, OpEvmTypes> {
    let enforce_balance_check = config.version().feature(EvmFeatures::BALANCE_CHECK);
    let mut adjusted = *config.version();
    adjusted
        .features
        .remove(EvmFeatures::BALANCE_CHECK | EvmFeatures::BALANCE_TOP_UP);
    let config = config.with_version(adjusted);
    Evm::new_with_execution_config_and_ext(
        config,
        spec,
        block_env.with_ext(()),
        registry,
        db,
        precompiles,
        OpEvmExt {
            enforce_balance_check,
            ..OpEvmExt::default()
        },
    )
}

/// Credits `delta` to `addr` matching `revm`'s `JournaledAccountTr::incr_balance`:
/// always touches the account, and leaves its balance unchanged if `balance + delta`
/// would overflow `U256` (instead of `evm2`'s wrapping `add_balance`).
#[inline]
fn credit_balance_checked(
    host: &mut Evm<'_, OpEvmTypes>,
    addr: &Address,
    delta: U256,
) -> DbResult<()> {
    let mut acc = host.state_mut().account(addr)?;
    if acc.balance().checked_add(delta).is_some() {
        acc.add_balance(delta);
    } else {
        acc.add_balance(U256::ZERO);
    }
    Ok(())
}

/// Computes `tx`'s maximum upfront balance requirement matching `revm`'s
/// `Transaction::max_balance_spending` (`u128` checked gas multiplication + `U256` checked
/// additions for `value` and EIP-4844 `max_data_fee`).
fn max_balance_spending_revm(tx: &TxEnvelope) -> Result<U256, OpInvalidTransaction> {
    let gas_cost = (tx.gas_limit() as u128)
        .checked_mul(tx.max_fee_per_gas())
        .ok_or(OpInvalidTransaction::OverflowPaymentInTransaction)?;
    let mut max_spending = U256::from(gas_cost)
        .checked_add(tx.value())
        .ok_or(OpInvalidTransaction::OverflowPaymentInTransaction)?;
    if let TxEnvelope::Eip4844(b) = tx {
        let total_blob_gas =
            (DATA_GAS_PER_BLOB as u128) * (b.tx().blob_versioned_hashes.len() as u128);
        let data_fee = U256::from(total_blob_gas.saturating_mul(b.tx().max_fee_per_blob_gas));
        max_spending = max_spending
            .checked_add(data_fee)
            .ok_or(OpInvalidTransaction::OverflowPaymentInTransaction)?;
    }
    Ok(max_spending)
}

/// Computes `tx`'s effective balance spending matching `revm`'s
/// `Transaction::effective_balance_spending` (`u128` checked gas multiplication + `U256`
/// checked additions for `value` and EIP-4844 `blob_fee`).
fn effective_balance_spending_revm(
    tx: &TxEnvelope,
    block_basefee: U256,
    block_blob_basefee: U256,
) -> Result<U256, OpInvalidTransaction> {
    let base_fee: u128 = block_basefee.saturating_to();
    let eff_gas_price: u128 = match tx {
        TxEnvelope::Legacy(_) | TxEnvelope::Eip2930(_) => tx.max_fee_per_gas(),
        _ => {
            let max_price = tx.max_fee_per_gas();
            match tx.max_priority_fee_per_gas() {
                Some(prio) => max_price.min(base_fee.saturating_add(prio)),
                None => max_price,
            }
        }
    };
    let gas_cost = (tx.gas_limit() as u128)
        .checked_mul(eff_gas_price)
        .ok_or(OpInvalidTransaction::OverflowPaymentInTransaction)?;
    let mut eff_spending = U256::from(gas_cost)
        .checked_add(tx.value())
        .ok_or(OpInvalidTransaction::OverflowPaymentInTransaction)?;
    if let TxEnvelope::Eip4844(b) = tx {
        let blob_gas = (DATA_GAS_PER_BLOB as u128) * (b.tx().blob_versioned_hashes.len() as u128);
        let blob_price: u128 = block_blob_basefee.saturating_to();
        eff_spending = eff_spending
            .checked_add(U256::from(blob_price.saturating_mul(blob_gas)))
            .ok_or(OpInvalidTransaction::OverflowPaymentInTransaction)?;
    }
    Ok(eff_spending)
}

/// Validates OP pre-conditions (`enveloped_tx.is_some()`, chain ID, tx gas cap, fork support,
/// dynamic-fee priority/basefee order) and loads `L1BlockInfo` for post-Bedrock transactions.
fn prevalidate_ethereum_tx(
    host: &mut Evm<'_, OpEvmTypes>,
    envelope: &OpTxEnvelope,
    caller: Address,
    ty: u8,
) -> HandlerResult<()> {
    host.ext_mut().reset_tx_scratch();
    host.ext_mut().current_tx_caller = caller;

    let spec = host.config_spec_id();
    let Some(base) = envelope.as_ethereum() else {
        return Err(HandlerError::WrongTransactionType { expected: ty });
    };

    if !spec.is_legacy() && envelope.enveloped_tx().is_none() {
        return Err(OpInvalidTransaction::MissingEnvelopedTx.into());
    }

    // Match revm `validate_tx_env` order: chain_id -> tx_gas_limit_cap -> fork support -> priority/basefee.
    ethereum::validate_chain_id(host.version(), base.chain_id(), ty == 0)?;
    ethereum::validate_tx_gas_limit_cap(host.version(), base.gas_limit())?;

    let base_spec = SpecId::from(spec);
    let supported = match ty {
        0 => true,
        1 => base_spec.enables(SpecId::BERLIN),
        2 => base_spec.enables(SpecId::LONDON),
        3 => base_spec.enables(SpecId::CANCUN),
        4 => base_spec.enables(SpecId::PRAGUE),
        _ => false,
    };
    if !supported {
        return Err(HandlerError::UnsupportedTransactionType(ty));
    }

    if matches!(ty, 2..=4) {
        let max_fee = U256::from(base.max_fee_per_gas());
        let max_priority = U256::from(base.max_priority_fee_per_gas().unwrap_or_default());
        ethereum::validate_priority_fee(host.version(), max_fee, max_priority)?;
        let eff_price = ethereum::effective_gas_price(max_fee, max_priority, host.block().basefee);
        ethereum::validate_gas_price(host.version(), eff_price, host.block().basefee)?;
    }

    if let Some(op_spec) = spec.op_spec() {
        let info = prepare_tx_l1_block_info(host, op_spec, envelope.is_read_only())?;
        host.ext_mut().current_tx_l1_info = Some(info);
    }

    Ok(())
}

/// Enforces `op-revm`'s exact sender-account validation order (`EIP-3607 -> Nonce ->
/// OP additional_cost -> max_balance_spending [when enforce_balance_check] ->
/// effective_balance_spending`) before `evm2`'s `validate_sender_and_bump_nonce` runs.
fn precheck_op_sender_balance(
    host: &mut Evm<'_, OpEvmTypes>,
    envelope: &OpTxEnvelope,
    caller: Address,
) -> HandlerResult<()> {
    if !host.feature(EvmFeatures::FEE_CHARGE) {
        return Ok(());
    }
    let Some(base) = envelope.as_ethereum() else {
        return Ok(());
    };
    let has_nonce_check = host.feature(EvmFeatures::NONCE_CHECK);
    let has_eip3607 = host.feature(EvmFeatures::EIP3607);
    let has_eip7702 = host.feature(EvmFeatures::EIP7702);
    let enforce_balance_check = host.ext().enforce_balance_check;

    let (orig_balance, state_nonce) = {
        let mut sender = host.state_mut().account(&caller)?;
        if has_eip3607 && !sender.is_empty_code_hash() {
            let code = sender.load_code()?;
            if !code.is_empty() && !(has_eip7702 && code.is_eip7702()) {
                return Err(HandlerError::RejectCallerWithCode);
            }
        }
        (sender.balance(), sender.nonce())
    };
    if has_nonce_check && state_nonce != base.nonce() {
        return Err(HandlerError::InvalidNonce {
            expected: state_nonce,
            got: base.nonce(),
        });
    }

    let additional_cost = if let Some(op_spec) = host.config_spec_id().op_spec() {
        let Some(enveloped_tx) = envelope.enveloped_tx() else {
            return Err(OpInvalidTransaction::MissingEnvelopedTx.into());
        };
        host.ext_mut()
            .current_tx_l1_info
            .as_mut()
            .expect("L1BlockInfo prepared for post-Bedrock OP transaction")
            .tx_cost(enveloped_tx.as_ref(), U256::from(base.gas_limit()), op_spec)
    } else {
        U256::ZERO
    };

    let Some(rem_balance) = orig_balance.checked_sub(additional_cost) else {
        return Err(HandlerError::InsufficientFunds {
            fee: additional_cost,
            balance: orig_balance,
        });
    };

    if enforce_balance_check {
        let max_upfront = max_balance_spending_revm(base)?;
        if rem_balance < max_upfront {
            return Err(HandlerError::InsufficientFunds {
                fee: max_upfront,
                balance: rem_balance,
            });
        }
    }

    let _ = effective_balance_spending_revm(base, host.block().basefee, host.block().blob_basefee)?;
    Ok(())
}

struct OpHooks;

impl TxHandlerHooks<OpEvmTypes> for OpHooks {
    fn adjust_intrinsic_gas(
        host: &mut Evm<'_, OpEvmTypes>,
        envelope: &OpTxEnvelope,
        intrinsic: &mut u64,
        initial_state_gas: &mut u64,
        floor_gas: &mut u64,
    ) -> HandlerResult<()> {
        // Validate intrinsic & floor gas first so under-gassed transactions fail with
        // `IntrinsicGasTooLow` / `GasLimitBelowFloor` before sender account checks,
        // matching `revm` (`validate_initial_tx_gas` runs before `validate_against_state_and_deduct_caller`).
        let gas_limit = envelope.gas_limit();
        ethereum::validate_intrinsic_gas(gas_limit, *intrinsic, *initial_state_gas)?;
        ethereum::validate_floor_gas(gas_limit, *floor_gas)?;
        ethereum::validate_execution_gas_limit_cap(
            host.version(),
            gas_limit,
            *intrinsic,
            *floor_gas,
        )?;
        let caller = host.ext().current_tx_caller;
        precheck_op_sender_balance(host, envelope, caller)?;
        Ok(())
    }

    fn before_execution(
        host: &mut Evm<'_, OpEvmTypes>,
        envelope: &OpTxEnvelope,
        caller: Address,
        effective_upfront_fee: U256,
    ) -> HandlerResult<()> {
        let Some(base) = envelope.as_ethereum() else {
            return Ok(());
        };
        let spec = host.config_spec_id();
        let has_fee_charge = host.feature(EvmFeatures::FEE_CHARGE);
        let enforce_balance_check = host.ext().enforce_balance_check;

        if !has_fee_charge {
            // When FEE_CHARGE is off and a top-level CREATE cannot afford `tx.value`,
            // revm checks affordability in `make_create_frame` before bumping the creator's
            // nonce; undo `validate_sender_and_bump_nonce`'s eager bump in that case.
            if base.is_create() && !base.value().is_zero() {
                let mut account = host.state_mut().account(&caller)?;
                if account.balance() < base.value() {
                    let prev_nonce = account.nonce().saturating_sub(1);
                    account.set_nonce(prev_nonce);
                }
            }
            return Ok(());
        }

        // Because `BALANCE_CHECK | BALANCE_TOP_UP` are cleared on the inner `Version`,
        // `account.balance()` here is still the caller's untouched pre-transaction balance.
        let additional_cost = if let Some(op_spec) = spec.op_spec() {
            let Some(enveloped_tx) = envelope.enveloped_tx() else {
                return Err(OpInvalidTransaction::MissingEnvelopedTx.into());
            };
            let info = host
                .ext_mut()
                .current_tx_l1_info
                .as_mut()
                .expect("L1BlockInfo prepared for post-Bedrock OP transaction");
            info.tx_cost(enveloped_tx.as_ref(), U256::from(base.gas_limit()), op_spec)
        } else {
            U256::ZERO
        };

        let mut account = host.state_mut().account(&caller)?;
        let orig_balance = account.balance();
        let Some(rem_balance) = orig_balance.checked_sub(additional_cost) else {
            return Err(HandlerError::InsufficientFunds {
                fee: additional_cost,
                balance: orig_balance,
            });
        };

        let mut new_balance = rem_balance.saturating_sub(effective_upfront_fee);
        if !enforce_balance_check {
            new_balance = new_balance.max(base.value());
        }
        account.set_balance(new_balance);
        Ok(())
    }

    fn settle_transaction(
        host: &mut Evm<'_, OpEvmTypes>,
        envelope: &OpTxEnvelope,
        settlement: GasSettlement<OpEvmTypes>,
    ) -> HandlerResult<TxResult<OpEvmTypes>> {
        let caller = settlement.caller;
        let gas_price = settlement.gas_price;
        let gas_limit = settlement.gas_limit;
        let spec = host.config_spec_id();
        let has_fee_charge = host.feature(EvmFeatures::FEE_CHARGE);

        let mut result = ethereum::finalize_gas(host, settlement)?;
        let precompile_ctx = host.ext_mut().top_level_precompile_halt.take();
        if result.stop == InstrStop::PrecompileError {
            result.ext.precompile_error_context = precompile_ctx;
        }
        let mut l1_info = host.ext_mut().current_tx_l1_info.take();

        let gas_used = result.tx_gas_used();

        if has_fee_charge {
            let gas_remaining = gas_limit.saturating_sub(gas_used);
            let mut caller_refund = U256::from(gas_remaining).saturating_mul(gas_price);
            if let (Some(op_spec), Some(info)) = (spec.op_spec(), l1_info.as_ref()) {
                caller_refund = caller_refund.saturating_add(operator_fee_refund_for_gas(
                    info, gas_limit, gas_used, op_spec,
                ));
            }
            credit_balance_checked(host, &caller, caller_refund)?;
        }

        if envelope.is_read_only() {
            return Ok(result);
        }

        // Committed execution: pay coinbase (when FEE_CHARGE is active) and OP fee vaults.
        if has_fee_charge {
            let beneficiary_gas_price = if SpecId::from(spec).enables(SpecId::LONDON) {
                gas_price.saturating_sub(host.block().basefee)
            } else {
                gas_price
            };
            let beneficiary = host.block().beneficiary;
            let beneficiary_reward = U256::from(gas_used).saturating_mul(beneficiary_gas_price);
            credit_balance_checked(host, &beneficiary, beneficiary_reward)?;
        }

        if let Some(op_spec) = spec.op_spec() {
            let Some(enveloped_tx) = envelope.enveloped_tx() else {
                return Err(OpInvalidTransaction::MissingEnvelopedTx.into());
            };
            let info = l1_info
                .as_mut()
                .expect("L1BlockInfo prepared for post-Bedrock OP transaction");
            let l1_cost = info.calculate_tx_l1_cost(enveloped_tx.as_ref(), op_spec);
            let operator_fee_cost = if op_spec.is_enabled_in(OpSpecId::ISTHMUS) {
                info.operator_fee_charge(enveloped_tx.as_ref(), U256::from(gas_used), op_spec)
            } else {
                U256::ZERO
            };
            let base_fee_amount = host.block().basefee.saturating_mul(U256::from(gas_used));

            // Match `OpHandler::reward_beneficiary`: credit all three OP vaults (including
            // zero amounts, which touch the vault accounts) outside the `FEE_CHARGE` guard.
            for (recipient, amount) in [
                (L1_FEE_RECIPIENT, l1_cost),
                (BASE_FEE_RECIPIENT, base_fee_amount),
                (OPERATOR_FEE_RECIPIENT, operator_fee_cost),
            ] {
                credit_balance_checked(host, &recipient, amount)?;
            }
        }

        Ok(result)
    }
}

fn run_prepare_with_op_balance_order<Tx>(
    req: &mut TxRequest<'_, '_, OpEvmTypes, Tx>,
    ty: u8,
    prepare: fn(&mut TxRequest<'_, '_, OpEvmTypes, Tx>) -> HandlerResult<PreparedTx>,
) -> HandlerResult<PreparedTx> {
    prevalidate_ethereum_tx(req.host, req.envelope, req.tx.signer(), ty)?;
    prepare(req)
}

enum PreparedLegacyOpTx {
    RejectedWhitelist(TxResult<OpEvmTypes>),
    Prepared(PreparedTx),
}

fn prepare_legacy_op(
    req: &mut TxRequest<'_, '_, OpEvmTypes, TxLegacy>,
) -> HandlerResult<PreparedLegacyOpTx> {
    req.host.ext_mut().reset_tx_scratch();
    if req.host.config_spec_id() == OpEvm2Spec::LegacyIstanbul {
        let tx = req.tx.inner();
        if let Some(rejected) = check_top_level_legacy_whitelist(
            req.host,
            req.tx.signer(),
            tx.to,
            &tx.input,
            tx.gas_limit,
        )? {
            return Ok(PreparedLegacyOpTx::RejectedWhitelist(rejected));
        }
    }
    run_prepare_with_op_balance_order(req, 0, legacy::prepare_with_hooks::<OpEvmTypes, OpHooks>)
        .map(PreparedLegacyOpTx::Prepared)
}

fn execute_legacy_op(
    req: TxRequest<'_, '_, OpEvmTypes, TxLegacy>,
    prepared: PreparedLegacyOpTx,
) -> HandlerResult<TxResult<OpEvmTypes>> {
    match prepared {
        PreparedLegacyOpTx::RejectedWhitelist(res) => Ok(res),
        PreparedLegacyOpTx::Prepared(prepared) => {
            legacy::execute_prepared::<OpEvmTypes, OpHooks>(req, prepared)
        }
    }
}

fn prepare_eip2930_op(
    req: &mut TxRequest<'_, '_, OpEvmTypes, TxEip2930>,
) -> HandlerResult<PreparedTx> {
    run_prepare_with_op_balance_order(req, 1, eip2930::prepare_with_hooks::<OpEvmTypes, OpHooks>)
}

fn prepare_eip1559_op(
    req: &mut TxRequest<'_, '_, OpEvmTypes, TxEip1559>,
) -> HandlerResult<PreparedTx> {
    run_prepare_with_op_balance_order(req, 2, eip1559::prepare_with_hooks::<OpEvmTypes, OpHooks>)
}

fn prepare_eip4844_op(
    req: &mut TxRequest<'_, '_, OpEvmTypes, TxEip4844Variant>,
) -> HandlerResult<PreparedTx> {
    run_prepare_with_op_balance_order(req, 3, eip4844::prepare_with_hooks::<OpEvmTypes, OpHooks>)
}

fn prepare_eip7702_op(
    req: &mut TxRequest<'_, '_, OpEvmTypes, LazyTxEip7702>,
) -> HandlerResult<PreparedTx> {
    run_prepare_with_op_balance_order(req, 4, eip7702::prepare_with_hooks::<OpEvmTypes, OpHooks>)
}

/// Rolls back all transaction changes to `checkpoint`, bumps `caller` nonce once,
/// credits `mint`, and returns a `FailedDeposit` halt result (`OpHandler::catch_error_failed_deposit`).
fn finish_failed_deposit(
    host: &mut Evm<'_, OpEvmTypes>,
    checkpoint: StateCheckpoint,
    caller: Address,
    tx: &OpDepositTx,
    op_spec: OpSpecId,
) -> HandlerResult<TxResult<OpEvmTypes>> {
    let features = host.version().features;
    host.state_mut().rollback(checkpoint, features);
    host.ext_mut().reset_tx_scratch();
    host.ext_mut().current_tx_caller = caller;

    {
        let mut acc = host.state_mut().account(&caller)?;
        if acc.nonce() < u64::MAX {
            acc.bump_nonce();
        }
    }
    credit_balance_checked(host, &caller, U256::from(tx.mint.unwrap_or_default()))?;

    let gas_used = if op_spec.is_enabled_in(OpSpecId::REGOLITH) || !tx.is_system_transaction {
        tx.gas_limit
    } else {
        0
    };

    Ok(TxResultExt {
        status: false,
        // Use a non-OOG halt stop so `TxResultExt::is_halt()` is true while `estimateGas`
        // never misclassifies `FailedDeposit` as a retryable out-of-gas stop.
        stop: InstrStop::OutOfFunds,
        total_gas_spent: gas_used,
        ext: OpTxResultExt {
            failed_deposit: true,
            precompile_error_context: None,
        },
        ..TxResultExt::default()
    })
}

/// Executes an Optimism `0x7E` Deposit transaction, matching `OpHandler` across Bedrock and Regolith+.
fn execute_deposit(
    req: TxRequest<'_, '_, OpEvmTypes, OpDepositTx>,
    (): (),
) -> HandlerResult<TxResult<OpEvmTypes>> {
    let is_read_only = req.envelope.is_read_only();
    let host = req.host;
    let caller = req.tx.signer();
    let tx = req.tx.inner();
    host.ext_mut().reset_tx_scratch();
    if !is_read_only {
        // A committed deposit (such as L1AttributesDeposited) can mutate `L1_BLOCK_CONTRACT`;
        // clear any cached read-only `L1BlockInfo` snapshot on this EVM instance.
        host.ext_mut().read_only_l1_block_info = None;
    }
    host.ext_mut().current_tx_caller = caller;

    let op_spec = host
        .config_spec_id()
        .op_spec()
        .ok_or(HandlerError::UnsupportedTransactionType(DEPOSIT_TX_TYPE))?;
    let is_regolith = op_spec.is_enabled_in(OpSpecId::REGOLITH);
    let checkpoint = host.state_mut().checkpoint();

    // Post-Regolith system deposit transactions are rejected as FailedDeposit.
    if tx.is_system_transaction && is_regolith {
        return finish_failed_deposit(host, checkpoint, caller, tx, op_spec);
    }

    // Deposits skip ordinary env & EIP-7825 / EIP-3860 length checks, but still validate
    // intrinsic gas (including EIP-3860 initcode word cost) and EIP-7623 calldata floor gas.
    let (intrinsic, floor_gas) =
        ethereum::intrinsic_and_floor_gas(host.version(), caller, tx.to, &tx.input, 0, 0, tx.value);
    if ethereum::validate_intrinsic_gas(tx.gas_limit, intrinsic, 0).is_err()
        || ethereum::validate_floor_gas(tx.gas_limit, floor_gas).is_err()
    {
        return finish_failed_deposit(host, checkpoint, caller, tx, op_spec);
    }

    // Pre-credit mint, deduct effective gas spending (using revm's `u128` checked gas product
    // without deducting `tx.value`, which the initial frame transfers), floor at `tx.value`
    // when `enforce_balance_check` is disabled (independent of `FEE_CHARGE`, matching `OpHandler`),
    // and bump nonce following revm's CALL vs CREATE affordability rule.
    let gas_price = U256::from(tx.gas_price);
    let Some(effective_gas_u128) = (tx.gas_limit as u128).checked_mul(tx.gas_price) else {
        return finish_failed_deposit(host, checkpoint, caller, tx, op_spec);
    };
    let effective_gas_spending = U256::from(effective_gas_u128);
    if effective_gas_spending.checked_add(tx.value).is_none() {
        return finish_failed_deposit(host, checkpoint, caller, tx, op_spec);
    }

    let enforce_balance_check = host.ext().enforce_balance_check;
    let (sender_nonce, post_deduct_balance) = {
        let mut sender = host.state_mut().account(&caller)?;
        let orig_nonce = sender.nonce();
        let mut new_balance = sender
            .balance()
            .saturating_add(U256::from(tx.mint.unwrap_or_default()))
            .saturating_sub(effective_gas_spending);
        if !enforce_balance_check {
            new_balance = new_balance.max(tx.value);
        }
        sender.set_balance(new_balance);
        sender.warm();
        if tx.to.is_call() {
            if orig_nonce < u64::MAX {
                sender.bump_nonce();
            }
        } else if new_balance >= tx.value && orig_nonce < u64::MAX {
            // Top-level CREATE: revm checks `balance >= value && nonce < u64::MAX` in
            // `make_create_frame` before bumping the creator's nonce.
            sender.bump_nonce();
        }
        (orig_nonce, new_balance)
    };

    ethereum::warm_base_accounts(host, tx.to);

    *host.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price,
        chain_id: U256::from(host.version().chain_id),
        ..TxEnvExt::default()
    };

    // Deposits are exempt from EIP-7825's execution gas cap (`OpHandler::tx_gas`).
    let execution_gas_limit = tx.gas_limit - intrinsic;
    let mut tx_gas = GasTracker::new(execution_gas_limit);
    let mut message_res =
        if tx.to.is_create() && post_deduct_balance >= tx.value && sender_nonce == u64::MAX {
            // Match `revm` `EthFrame::make_create_frame`: when `caller.nonce == u64::MAX`
            // and `caller.balance >= value`, `!caller_info.bump_nonce()` returns early with
            // `InstructionResult::Return`, `address = None`, and all execution gas unused
            // without running initcode or transferring `tx.value`.
            MessageResultExt {
                stop: InstrStop::Return,
                gas: tx_gas,
                ..MessageResultExt::default()
            }
        } else {
            let frame = ethereum::prepare_initial_frame(
                host,
                caller,
                sender_nonce,
                tx.to,
                &tx.input,
                tx.value,
                &mut tx_gas,
            )?;
            ethereum::execute_initial_frame(host, frame, &mut tx_gas, execution_gas_limit, 0)?
        };

    // Bedrock deposit gas reporting & no-refund rules (`OpHandler::last_frame_result` & `refund`).
    if !is_regolith {
        message_res.gas.spend_all();
        message_res.gas.set_refunded(0);
    }

    let max_refund_quotient = if is_regolith {
        host.version().gas_params.get(GasId::MaxRefundQuotient)
    } else {
        0
    };
    let refunded = if max_refund_quotient == 0 {
        0
    } else {
        message_res.final_refund(tx.gas_limit, max_refund_quotient)
    };
    let mut total_gas_spent = if !is_regolith {
        if tx.is_system_transaction && message_res.is_success() {
            0
        } else {
            tx.gas_limit
        }
    } else {
        tx.gas_limit
            .saturating_sub(message_res.gas.remaining())
            .saturating_sub(message_res.gas.reservoir())
    };
    let eff_floor_gas = if is_regolith { floor_gas } else { 0 };
    if !is_regolith && tx.is_system_transaction && message_res.is_success() {
        total_gas_spent = 0;
    }

    let precompile_ctx = host.ext_mut().top_level_precompile_halt.take();
    let result = TxResultExt {
        status: message_res.is_success(),
        total_gas_spent,
        state_gas_spent: 0,
        refunded,
        floor_gas: eff_floor_gas,
        stop: message_res.stop,
        output: message_res.output,
        created_address: message_res.created_address,
        ext: OpTxResultExt {
            failed_deposit: false,
            precompile_error_context: if message_res.stop == InstrStop::PrecompileError {
                precompile_ctx
            } else {
                None
            },
        },
        ..TxResultExt::default()
    };

    // Post-Regolith: any deposit transaction that halts (`is_halt()`, which includes
    // `OutOfFunds` / `CreateCollision` as well as exceptional opcode halts, while excluding
    // `REVERT`!) rolls back to the pre-tx checkpoint and becomes `FailedDeposit`.
    if is_regolith && result.is_halt() {
        return finish_failed_deposit(host, checkpoint, caller, tx, op_spec);
    }

    // Reimburse unused gas if `tx.gas_price > 0` and `FEE_CHARGE` is active (deposits pay no
    // coinbase tip or OP fee vaults).
    if host.feature(EvmFeatures::FEE_CHARGE) && !gas_price.is_zero() {
        let gas_used = result.tx_gas_used();
        let caller_refund = U256::from(tx.gas_limit.saturating_sub(gas_used)) * gas_price;
        credit_balance_checked(host, &caller, caller_refund)?;
    }

    Ok(result)
}

fn prepare_deposit(req: &mut TxRequest<'_, '_, OpEvmTypes, OpDepositTx>) -> HandlerResult<()> {
    // Deposits are never rejected at the transaction-validity boundary; post-Regolith system
    // deposits and under-gassed deposits execute into `FailedDeposit`.
    if req.host.config_spec_id().op_spec().is_none() {
        return Err(HandlerError::UnsupportedTransactionType(DEPOSIT_TX_TYPE));
    }
    Ok(())
}

/// Builds the transaction handler registry for `spec`.
pub fn op_tx_registry(spec: OpEvm2Spec) -> TxRegistry<OpEvmTypes, TxResult<OpEvmTypes>> {
    let mut registry = TxRegistry::new().with_handler(
        0,
        |tx: &OpTxEnvelope| tx.as_ethereum().and_then(TxEnvelope::as_legacy),
        handler(prepare_legacy_op, execute_legacy_op),
    );

    if spec.is_legacy() {
        if SpecId::from(spec).enables(SpecId::BERLIN) {
            registry.register(
                1,
                |tx: &OpTxEnvelope| tx.as_ethereum().and_then(TxEnvelope::as_eip2930),
                handler(
                    prepare_eip2930_op,
                    eip2930::execute_prepared::<OpEvmTypes, OpHooks>,
                ),
            );
        }
        return registry;
    }

    // Post-Bedrock OP Stack: register 0x01..=0x04 through `prevalidate_ethereum_tx` so
    // `MissingEnvelopedTx`, `InvalidChainId`, and `TxGasLimitGreaterThanCap` run before
    // fork-activation `UnsupportedTransactionType`, matching `OpHandler::validate_env`.
    registry.register(
        1,
        |tx: &OpTxEnvelope| tx.as_ethereum().and_then(TxEnvelope::as_eip2930),
        handler(
            prepare_eip2930_op,
            eip2930::execute_prepared::<OpEvmTypes, OpHooks>,
        ),
    );
    registry.register(
        2,
        |tx: &OpTxEnvelope| tx.as_ethereum().and_then(TxEnvelope::as_eip1559),
        handler(
            prepare_eip1559_op,
            eip1559::execute_prepared::<OpEvmTypes, OpHooks>,
        ),
    );
    registry.register(
        3,
        |tx: &OpTxEnvelope| tx.as_ethereum().and_then(TxEnvelope::as_eip4844),
        handler(
            prepare_eip4844_op,
            eip4844::execute_prepared::<OpEvmTypes, OpHooks>,
        ),
    );
    registry.register(
        4,
        |tx: &OpTxEnvelope| tx.as_ethereum().and_then(TxEnvelope::as_eip7702),
        handler(
            prepare_eip7702_op,
            eip7702::execute_prepared::<OpEvmTypes, OpHooks>,
        ),
    );
    registry.register(
        DEPOSIT_TX_TYPE,
        OpTxEnvelope::as_deposit,
        handler(prepare_deposit, execute_deposit),
    );

    registry
}
