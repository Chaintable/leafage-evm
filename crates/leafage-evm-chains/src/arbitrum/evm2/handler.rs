//! Arbitrum Nitro, ApeChain, and Classic transaction handlers and [`Evm`] constructor for `evm2`.

use super::{
    classic::{execute_classic_legacy_tx, reject_classic_non_legacy_tx, validate_classic_tx},
    inspector::ArbitrumRunner,
    instructions::collects_tips,
    multigas::intrinsic_multi_gas,
    stylus::execute_stylus_instruction,
    tx::ArbitrumTxEnvelope,
    ArbitrumEvmExt, ArbitrumEvmTypes, ArbitrumInvalidTransaction, ArbitrumSpecId, ArbitrumTxEnvExt,
    ArbitrumTxResultExt,
};
use crate::arbitrum::arbos_state::{self, ArbPricing};
use crate::arbitrum::evm::{
    ArbPosterCharge, ArbResourceKind, ArbRetryableState, ArbitrumExecutionContext, RetryableError,
    SubmitRetryableHalt, SubmitRetryableOutcome, NUM_RESOURCE_KIND,
};
use crate::arbitrum::host::ArbHost;
use crate::arbitrum::precompile::{
    ape_on_create, ape_on_selfdestruct, ape_on_tx_end, L1_PRICER_FUNDS_POOL_ADDRESS,
};
use crate::arbitrum::tx::{
    ArbitrumRetryTx, ArbitrumSubmitRetryableTx, ARBITRUM_RETRY_TX_TYPE,
    ARBITRUM_SUBMIT_RETRYABLE_TX_TYPE,
};
use alloy::consensus::{
    transaction::TxEip4844Variant, Transaction, TxEip1559, TxEip2930, TxLegacy,
};
use alloy::eips::eip4844::{DATA_GAS_PER_BLOB, VERSIONED_HASH_VERSION_KZG};
use alloy::primitives::{Address, Bytes, B256, U256};
use evm2::{
    env::{BlockEnv, TxEnvExt},
    ethereum::{
        self,
        eip7702::{apply_auth_list, eip7702_authorization_gas, AuthRefunds, RuntimeAuthCharges},
        LazyTxEip7702,
    },
    evm::{precompile::PrecompileProvider, DbResult, DynDatabase},
    interpreter::{GasTracker, InstrStop},
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    version::GasId,
    Evm, EvmFeatures, ExecutionConfig, SpecId, TxResult, TxResultExt,
};

const ARBOS_VERSION_L1_PRICER_FUNDS_POOL: u64 = 2;
const ARBOS_VERSION_L1_FEES_AVAILABLE: u64 = 10;
const ARBOS_VERSION_PER_TX_GAS_LIMIT: u64 = 50;
const ARBOS_VERSION_MULTI_GAS: u64 = 60;
const ARBOS_VERSION_MULTI_GAS_REFUND_FIX: u64 = 61;

fn map_retryable_err(err: RetryableError<evm2::DatabaseError>) -> HandlerError {
    match err {
        RetryableError::Database(db) => HandlerError::Database(db),
        RetryableError::Custom(msg) => HandlerError::Fatal(msg.into()),
    }
}

#[inline]
fn l2_basefee(evm: &Evm<'_, ArbitrumEvmTypes>) -> u128 {
    evm.ext()
        .exec
        .current_l2_basefee()
        .map(u128::from)
        .unwrap_or_else(|| evm.block().basefee.saturating_to::<u128>())
}

fn tx_fee_prices(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    envelope: &ArbitrumTxEnvelope,
) -> DbResult<(u128, u128)> {
    let basefee = l2_basefee(evm);
    let message_gas_price = envelope.nitro_message_gas_price(basefee);
    let collect_tips = collects_tips(evm)?;
    let settlement_gas_price = if collect_tips {
        message_gas_price
    } else {
        message_gas_price.min(basefee)
    };
    let poster_pricing_gas_price = if collect_tips && message_gas_price != 0 {
        message_gas_price
    } else {
        basefee
    };
    Ok((settlement_gas_price, poster_pricing_gas_price))
}

fn validate_l2_basefee(
    evm: &Evm<'_, ArbitrumEvmTypes>,
    envelope: &ArbitrumTxEnvelope,
) -> HandlerResult<()> {
    if !evm.feature(EvmFeatures::BASE_FEE_CHECK) {
        return Ok(());
    }
    let basefee = l2_basefee(evm);
    if basefee == 0 {
        return Ok(());
    }
    let effective = envelope.effective_gas_price_at(basefee);
    if effective != 0 && effective < basefee {
        return Err(HandlerError::FeeCapLessThanBaseFee {
            max_fee_per_gas: U256::from(effective),
            base_fee: U256::from(basefee),
        });
    }
    Ok(())
}

fn validate_blobs(blobs: &[B256], max_blobs: usize) -> HandlerResult<()> {
    if blobs.is_empty() {
        return Err(HandlerError::EmptyBlobs);
    }
    if blobs.len() > max_blobs {
        return Err(HandlerError::TooManyBlobs {
            have: blobs.len(),
            max: max_blobs,
        });
    }
    if blobs.iter().any(|b| b[0] != VERSIONED_HASH_VERSION_KZG) {
        return Err(HandlerError::BlobVersionNotSupported);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct PreparedNitroTx {
    caller: Address,
    sender_nonce: u64,
    intrinsic_gas: u64,
    floor_gas: u64,
    settlement_gas_price: u128,
}

/// Shared Nitro transaction validation + pre-execution caller deduction (`0x00..=0x04`, `0x68`).
fn prepare_nitro_tx(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    caller: Address,
    envelope: &ArbitrumTxEnvelope,
    require_chain_id: bool,
    check_priority_fee: bool,
) -> HandlerResult<PreparedNitroTx> {
    evm.ext_mut().reset_for_next_tx();

    if let Some(retry) = envelope.as_retryable_redeem() {
        ArbRetryableState::new(evm)
            .prepare_redeem(retry)
            .map_err(map_retryable_err)?;
    }

    if !envelope.is_retryable_redeem() {
        ethereum::validate_chain_id(evm.version(), envelope.chain_id(), !require_chain_id)?;
    }
    if check_priority_fee {
        let max_fee = U256::from(envelope.max_fee_per_gas());
        let max_prio = U256::from(envelope.max_priority_fee_per_gas().unwrap_or(0));
        ethereum::validate_priority_fee(evm.version(), max_fee, max_prio)?;
    }
    if let Some(eip4844) = envelope.as_eip4844() {
        let tx4844 = eip4844.tx();
        if evm.feature(EvmFeatures::BLOB_BASE_FEE_CHECK) {
            let max_blob = U256::from(tx4844.max_fee_per_blob_gas);
            if max_blob < evm.block().blob_basefee {
                return Err(HandlerError::BlobFeeCapLessThanBlobBaseFee {
                    max_fee_per_blob_gas: max_blob,
                    blob_base_fee: evm.block().blob_basefee,
                });
            }
        }
        validate_blobs(
            &tx4844.blob_versioned_hashes,
            evm.version().max_blobs_per_tx,
        )?;
    }
    let auth_count = if let Some(eip7702) = envelope.as_eip7702() {
        let count = eip7702.authorizations().len();
        if count == 0 {
            return Err(HandlerError::EmptyAuthorizationList);
        }
        count
    } else {
        0
    };

    validate_l2_basefee(evm, envelope)?;
    ethereum::validate_tx_gas_limit_cap(evm.version(), envelope.gas_limit())?;
    ethereum::validate_block_gas_limit(evm.version(), envelope.gas_limit(), evm.block().gas_limit)?;
    ethereum::validate_create_initcode(evm.version(), envelope.kind(), envelope.input())?;
    ethereum::validate_nonce_not_overflow(envelope.nonce())?;

    let (access_accounts, access_slots) = envelope
        .access_list()
        .map_or((0, 0), ethereum::access_list_counts);
    let (mut intrinsic_gas, floor_gas) = ethereum::intrinsic_and_floor_gas(
        evm.version(),
        caller,
        envelope.kind(),
        envelope.input(),
        access_accounts,
        access_slots,
        envelope.value(),
    );
    if auth_count != 0 {
        intrinsic_gas =
            intrinsic_gas.saturating_add(eip7702_authorization_gas(evm.version(), auth_count));
    }
    ethereum::validate_intrinsic_gas(envelope.gas_limit(), intrinsic_gas, 0)?;
    ethereum::validate_floor_gas(envelope.gas_limit(), floor_gas)?;
    ethereum::validate_execution_gas_limit_cap(
        evm.version(),
        envelope.gas_limit(),
        intrinsic_gas,
        floor_gas,
    )?;

    let (settlement_gas_price, poster_pricing_gas_price) = tx_fee_prices(evm, envelope)?;
    evm.ext_mut()
        .exec
        .begin_tx_fee_context(settlement_gas_price, poster_pricing_gas_price);

    let (blob_count, max_blob_fee) = match envelope.as_eip4844() {
        Some(tx4844) => {
            let inner = tx4844.tx();
            let blob_gas =
                U256::from(DATA_GAS_PER_BLOB) * U256::from(inner.blob_versioned_hashes.len());
            (
                inner.blob_versioned_hashes.len(),
                blob_gas.saturating_mul(U256::from(inner.max_fee_per_blob_gas)),
            )
        }
        None => (0, U256::ZERO),
    };
    let max_gas_cost = (envelope.gas_limit() as u128)
        .checked_mul(envelope.max_fee_per_gas())
        .map(U256::from)
        .and_then(|v| v.checked_add(envelope.value()))
        .and_then(|v| v.checked_add(max_blob_fee))
        .ok_or_else(|| {
            HandlerError::from(ArbitrumInvalidTransaction::OverflowPaymentInTransaction)
        })?;

    let has_nonce_check = evm.feature(EvmFeatures::NONCE_CHECK) && !envelope.is_retryable_redeem();
    let has_balance_check = evm.feature(EvmFeatures::BALANCE_CHECK);
    let has_balance_top_up = evm.feature(EvmFeatures::BALANCE_TOP_UP);
    let has_fee_charge = evm.feature(EvmFeatures::FEE_CHARGE);
    let has_eip3607 = evm.feature(EvmFeatures::EIP3607);
    let has_eip7702 = evm.feature(EvmFeatures::EIP7702);
    let blob_basefee = evm.block().blob_basefee;

    let sender_nonce = {
        let mut sender = evm.state_mut().account(&caller)?;
        if has_eip3607 && !sender.is_empty_code_hash() {
            let code = sender.load_code()?;
            if !code.is_empty() && !(has_eip7702 && code.is_eip7702()) {
                return Err(HandlerError::RejectCallerWithCode);
            }
        }
        let state_nonce = sender.nonce();
        ethereum::validate_nonce_not_overflow(state_nonce)?;
        if has_nonce_check && state_nonce != envelope.nonce() {
            return Err(HandlerError::InvalidNonce {
                expected: state_nonce,
                got: envelope.nonce(),
            });
        }
        if has_balance_check && sender.balance() < max_gas_cost {
            return Err(HandlerError::InsufficientFunds {
                fee: max_gas_cost,
                balance: sender.balance(),
            });
        }
        if has_fee_charge {
            let mut gas_spending = (envelope.gas_limit() as u128)
                .checked_mul(settlement_gas_price)
                .map(U256::from)
                .ok_or_else(|| {
                    HandlerError::from(ArbitrumInvalidTransaction::OverflowPaymentInTransaction)
                })?;
            if blob_count != 0 {
                let blob_gas = U256::from(DATA_GAS_PER_BLOB) * U256::from(blob_count);
                let blob_cost = blob_gas.saturating_mul(blob_basefee);
                gas_spending = gas_spending.checked_add(blob_cost).ok_or_else(|| {
                    HandlerError::from(ArbitrumInvalidTransaction::OverflowPaymentInTransaction)
                })?;
            }
            let _ = gas_spending.checked_add(envelope.value()).ok_or_else(|| {
                HandlerError::from(ArbitrumInvalidTransaction::OverflowPaymentInTransaction)
            })?;
            let mut new_balance = sender.balance().saturating_sub(gas_spending);
            if !has_balance_check {
                new_balance = new_balance.max(envelope.value());
            }
            sender.set_balance(new_balance);
        } else if !has_balance_check && has_balance_top_up && sender.balance() < envelope.value() {
            sender.set_balance(envelope.value());
        }
        sender.warm();
        sender.bump_nonce();
        state_nonce
    };

    ethereum::warm_base_accounts(evm, envelope.kind());
    if let Some(access_list) = envelope.access_list() {
        ethereum::warm_access_list(evm, access_list);
    }

    Ok(PreparedNitroTx {
        caller,
        sender_nonce,
        intrinsic_gas,
        floor_gas,
        settlement_gas_price,
    })
}

fn network_fee_account_untracked(evm: &mut Evm<'_, ArbitrumEvmTypes>) -> DbResult<Address> {
    let slot = arbos_state::slot_at(&[], arbos_state::NETWORK_FEE_ACCOUNT_OFFSET);
    let val = evm
        .state_mut()
        .storage_slot_untracked(&arbos_state::ARBOS_STATE_ADDRESS, &slot)?;
    let bytes = val.to_be_bytes::<32>();
    Ok(Address::from_slice(&bytes[12..]))
}

fn network_fee_account_journaled(evm: &mut Evm<'_, ArbitrumEvmTypes>) -> DbResult<Address> {
    let slot = arbos_state::slot_at(&[], arbos_state::NETWORK_FEE_ACCOUNT_OFFSET);
    let val = ArbHost::sload(evm, arbos_state::ARBOS_STATE_ADDRESS, slot)?;
    let bytes = val.to_be_bytes::<32>();
    Ok(Address::from_slice(&bytes[12..]))
}

fn add_to_l1_pricing_slot(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    offset: u64,
    delta: U256,
) -> DbResult<()> {
    if delta.is_zero() {
        return Ok(());
    }
    let key = arbos_state::child_key(&[], arbos_state::L1_PRICING_SUBSPACE);
    let slot = arbos_state::slot_at(&key, offset);
    let current = ArbHost::sload(evm, arbos_state::ARBOS_STATE_ADDRESS, slot)?;
    ArbHost::sstore(
        evm,
        arbos_state::ARBOS_STATE_ADDRESS,
        slot,
        current.saturating_add(delta),
    )
}

fn multi_gas_price(evm: &mut Evm<'_, ArbitrumEvmTypes>) -> DbResult<Option<U256>> {
    let Some(arbos_version) = evm.ext().exec.multi_gas_arbos_version() else {
        return Ok(None);
    };
    if arbos_version < ARBOS_VERSION_MULTI_GAS {
        return Ok(None);
    }

    let l2_key = arbos_state::child_key(&[], arbos_state::L2_PRICING_SUBSPACE);
    if arbos_version >= ARBOS_VERSION_MULTI_GAS_REFUND_FIX {
        let constraints_key = arbos_state::child_key(&l2_key, &[1]);
        let count_slot = arbos_state::slot_at(&constraints_key, 0);
        if ArbHost::sload(evm, arbos_state::ARBOS_STATE_ADDRESS, count_slot)?.is_zero() {
            return Ok(None);
        }
    }

    let block_basefee = if arbos_version >= ARBOS_VERSION_MULTI_GAS_REFUND_FIX {
        U256::from(l2_basefee(evm))
    } else {
        let bf_slot = arbos_state::slot_at(&l2_key, arbos_state::L2_BASE_FEE_WEI_OFFSET);
        ArbHost::sload(evm, arbos_state::ARBOS_STATE_ADDRESS, bf_slot)?
    };
    let fees_key = arbos_state::child_key(&l2_key, &[2]);
    let resources = *evm.ext().exec.multi_gas().resources();
    let mut total = U256::ZERO;
    for (resource, amount) in resources.into_iter().enumerate() {
        if amount == 0 {
            continue;
        }
        let fee_slot = arbos_state::slot_at(&fees_key, NUM_RESOURCE_KIND as u64 + resource as u64);
        let resource_fee = ArbHost::sload(evm, arbos_state::ARBOS_STATE_ADDRESS, fee_slot)?;
        let fee = if resource == ArbResourceKind::SingleDim as usize || resource_fee.is_zero() {
            block_basefee
        } else {
            resource_fee
        };
        total = total.saturating_add(fee.saturating_mul(U256::from(amount)));
    }
    Ok(Some(total))
}

fn apply_multi_gas_refund(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    caller: Address,
    tx_gas_used: u64,
    network_fee_account: Address,
) -> DbResult<()> {
    let Some(multi_gas_cost) = multi_gas_price(evm)? else {
        return Ok(());
    };
    let basefee = U256::from(l2_basefee(evm));
    let single_gas_cost = basefee.saturating_mul(U256::from(tx_gas_used));
    if single_gas_cost <= multi_gas_cost {
        return Ok(());
    }
    let refund = single_gas_cost - multi_gas_cost;
    if !ArbHost::decr_balance(evm, network_fee_account, refund)? {
        return Ok(());
    }
    let _ = ArbHost::incr_balance(evm, caller, refund)?;
    Ok(())
}

fn reward_beneficiary_nitro(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    envelope: &ArbitrumTxEnvelope,
    caller: Address,
    tx_gas_used: u64,
) -> HandlerResult<()> {
    if evm.ext().skip_beneficiary_reward
        || !evm.feature(EvmFeatures::FEE_CHARGE)
        || envelope.is_retryable_redeem()
    {
        return Ok(());
    }

    let fee_context = evm.ext().exec.tx_fee_context().ok_or_else(|| {
        HandlerError::Fatal("Arbitrum transaction fee context is not initialized".into())
    })?;
    let effective_gas_price = fee_context.settlement_gas_price();
    let basefee = l2_basefee(evm);
    let arbos_version = evm.ext().exec.current_arbos_version();
    let poster_charge = evm.ext().exec.current_poster_charge().unwrap_or_default();
    let compute_gas = tx_gas_used.saturating_sub(poster_charge.poster_gas);
    let network_fee = U256::from(
        effective_gas_price
            .min(basefee)
            .saturating_mul(compute_gas as u128),
    );
    let tip_fee = U256::from(
        effective_gas_price
            .saturating_sub(basefee)
            .saturating_mul(compute_gas as u128),
    );
    let poster_fee = if effective_gas_price == 0 {
        U256::ZERO
    } else {
        poster_charge.poster_fee
    };

    let beneficiary = network_fee_account_journaled(evm)?;
    let _ = ArbHost::incr_balance(evm, beneficiary, network_fee)?;

    if !tip_fee.is_zero() {
        let tip_recipient = fee_context.tip_recipient().ok_or_else(|| {
            HandlerError::Fatal("Arbitrum transaction tip recipient is not initialized".into())
        })?;
        let _ = ArbHost::incr_balance(evm, tip_recipient, tip_fee)?;
    }

    if !poster_fee.is_zero() {
        let poster_dest = if arbos_version < ARBOS_VERSION_L1_PRICER_FUNDS_POOL {
            evm.block().beneficiary
        } else {
            L1_PRICER_FUNDS_POOL_ADDRESS
        };
        let _ = ArbHost::incr_balance(evm, poster_dest, poster_fee)?;
    }

    if arbos_version >= ARBOS_VERSION_L1_FEES_AVAILABLE {
        add_to_l1_pricing_slot(evm, arbos_state::L1_FEES_AVAILABLE_OFFSET, poster_fee)?;
    }
    apply_multi_gas_refund(evm, caller, tx_gas_used, beneficiary)?;
    Ok(())
}

/// Executes and settles a prepared Nitro transaction (`0x00..=0x04`, `0x68`).
fn execute_prepared_nitro_tx(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    envelope: &ArbitrumTxEnvelope,
    prepared: PreparedNitroTx,
) -> HandlerResult<TxResult<ArbitrumEvmTypes>> {
    let PreparedNitroTx {
        caller,
        sender_nonce,
        intrinsic_gas,
        floor_gas,
        settlement_gas_price,
    } = prepared;

    let chain_id = evm.version().chain_id;
    let blob_hashes = envelope
        .blob_versioned_hashes()
        .unwrap_or_default()
        .iter()
        .copied()
        .map(Into::into)
        .collect();
    *evm.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price: U256::from(settlement_gas_price),
        chain_id: U256::from(chain_id),
        blob_hashes,
        ext: ArbitrumTxEnvExt::from_envelope(envelope),
        ..TxEnvExt::default()
    };

    // Start-tx hook: initialize MultiGas and clear per-tx open frames / poster charge.
    evm.ext_mut().exec.clear_open_contract_frames();
    evm.ext_mut().exec.clear_current_poster_charge();
    let arbos_version = evm.ext().exec.current_arbos_version();
    let intrinsic_mg = if arbos_version >= ARBOS_VERSION_MULTI_GAS {
        let (access_accounts, access_slots) = envelope
            .access_list()
            .map_or((0, 0), ethereum::access_list_counts);
        let auth_len = envelope
            .as_eip7702()
            .map_or(0, |tx| tx.authorizations().len());
        let is_legacy = matches!(
            alloy::eips::eip2718::Typed2718::ty(envelope),
            0x00 | ARBITRUM_RETRY_TX_TYPE
        );
        intrinsic_multi_gas(
            is_legacy,
            envelope.input(),
            access_accounts,
            access_slots,
            auth_len,
            intrinsic_gas,
        )
    } else {
        Default::default()
    };
    evm.ext_mut()
        .exec
        .begin_multi_gas(arbos_version, intrinsic_mg);

    // Gas-charging hook: snapshot pre-execution tip_recipient, compute poster gas,
    // record L1_UNITS_SINCE_UPDATE_OFFSET, and compute estimation `held_gas`.
    let read_only_snap = if evm.ext().skip_beneficiary_reward {
        evm.ext().base_state_snapshot
    } else {
        None
    };
    let tip_recipient = match read_only_snap {
        Some(snap) => snap.network_fee_account,
        None => network_fee_account_untracked(evm)?,
    };
    if !evm.ext_mut().exec.set_tx_tip_recipient(tip_recipient) {
        return Err(HandlerError::Fatal(
            "Arbitrum transaction fee context is not initialized".into(),
        ));
    }

    let fee_context = evm.ext().exec.tx_fee_context().ok_or_else(|| {
        HandlerError::Fatal("Arbitrum transaction fee context is not initialized".into())
    })?;
    let current_l2_bf = evm
        .ext()
        .exec
        .current_l2_basefee()
        .unwrap_or_else(|| evm.block().basefee.saturating_to::<u64>());
    let pricing = if current_l2_bf == 0 || envelope.is_retryable_redeem() {
        None
    } else if let Some(snap) = read_only_snap {
        snap.pricing
    } else {
        ArbPricing::read_from_evm2_state(evm.state_mut())?
    };
    let charge = if let Some(pricing) = pricing {
        pricing.gas_charging_charge(
            envelope,
            U256::from(fee_context.poster_pricing_gas_price()),
            envelope.context.gas_estimation,
        )
    } else {
        ArbPosterCharge::default()
    };

    evm.ext_mut().exec.set_current_poster_charge(charge);
    evm.ext_mut()
        .exec
        .record_multi_gas(ArbResourceKind::SingleDim, charge.poster_gas);

    let (execution_gas_limit, reservoir) =
        ethereum::initial_gas_and_reservoir(evm.version(), envelope.gas_limit(), intrinsic_gas, 0);
    let mut tx_gas =
        GasTracker::new_with_execution_gas_and_reservoir(execution_gas_limit, reservoir);

    let runtime_checkpoint = evm.state_mut().checkpoint();
    add_to_l1_pricing_slot(
        evm,
        arbos_state::L1_UNITS_SINCE_UPDATE_OFFSET,
        U256::from(charge.calldata_units),
    )?;

    if tx_gas.remaining() < charge.poster_gas {
        let features = evm.version().features;
        evm.state_mut().rollback(runtime_checkpoint, features);
        return Err(HandlerError::IntrinsicGasTooLow {
            required: intrinsic_gas.saturating_add(charge.poster_gas),
            got: envelope.gas_limit(),
        });
    }
    let _ = tx_gas.spend(charge.poster_gas);

    let held_gas = if envelope.context.gas_estimation {
        let l2_pricing_key = arbos_state::child_key(&[], arbos_state::L2_PRICING_SUBSPACE);
        let limit_offset = if arbos_version < ARBOS_VERSION_PER_TX_GAS_LIMIT {
            arbos_state::L2_PER_BLOCK_GAS_LIMIT_OFFSET
        } else {
            arbos_state::L2_PER_TX_GAS_LIMIT_OFFSET
        };
        let slot = arbos_state::slot_at(&l2_pricing_key, limit_offset);
        let mut computation_limit = evm
            .state_mut()
            .storage_slot_untracked(&arbos_state::ARBOS_STATE_ADDRESS, &slot)?
            .wrapping_to::<u64>();
        if arbos_version >= ARBOS_VERSION_PER_TX_GAS_LIMIT {
            computation_limit = computation_limit.saturating_sub(intrinsic_gas);
        }
        let held = tx_gas.remaining().saturating_sub(computation_limit);
        let _ = tx_gas.spend(held);
        held
    } else {
        0
    };

    // EIP-7702 authorization list phase (if type 0x04).
    let (auth_oog, execution_refund) = if let Some(tx7702) = envelope.as_eip7702() {
        if evm.feature(EvmFeatures::EIP2780) {
            let mut auth_charges = RuntimeAuthCharges::new(
                evm.version(),
                &mut tx_gas,
                caller,
                tx7702.to,
                tx7702.value,
            );
            let oog = apply_auth_list(evm, chain_id, tx7702.authorizations(), &mut auth_charges)?;
            (oog, 0)
        } else {
            let mut auth_refunds = AuthRefunds::new(evm.version());
            apply_auth_list(evm, chain_id, tx7702.authorizations(), &mut auth_refunds)?;
            (false, auth_refunds.execution_refund)
        }
    } else {
        (false, 0)
    };

    let frame_exec_limit = execution_gas_limit.saturating_sub(held_gas);
    let frame = if auth_oog {
        ethereum::halted_initial_frame(
            evm,
            caller,
            sender_nonce,
            envelope.kind(),
            envelope.input(),
            envelope.value(),
            &GasTracker::new_with_execution_gas_and_reservoir(frame_exec_limit, reservoir),
        )
    } else {
        ethereum::prepare_initial_frame(
            evm,
            caller,
            sender_nonce,
            envelope.kind(),
            envelope.input(),
            envelope.value(),
            &mut tx_gas,
        )?
    };
    if frame.runtime_oog {
        let features = evm.version().features;
        evm.state_mut().rollback(runtime_checkpoint, features);
    }

    let mut result =
        ethereum::execute_initial_frame(evm, frame, &mut tx_gas, frame_exec_limit, reservoir)?;

    if held_gas != 0 {
        result.gas.erase_cost(held_gas);
    }
    if execution_refund != 0 {
        result.gas.set_refunded(
            result
                .gas
                .refunded()
                .saturating_add(i64::try_from(execution_refund).unwrap_or(i64::MAX)),
        );
    }

    // Top-level CREATE post-hooks: MultiGas code-deposit growth and empty-initcode Ape hook.
    if envelope.kind().is_create() && result.is_success() {
        if evm.ext().exec.multi_gas_arbos_version().is_some() {
            let deposit_cost = (result.output.len() as u64)
                .saturating_mul(evm.version().gas_params.get(GasId::CodeDepositCost));
            evm.ext_mut()
                .exec
                .record_multi_gas(ArbResourceKind::StorageGrowth, deposit_cost);
        }
        if envelope.input().is_empty() && evm.ext().exec.ape_yield() {
            if let Some(created) = result.created_address {
                ape_on_create(evm, created)?;
            }
        }
    }

    // EIP-3529 refund cap subtracting `poster_gas` from refundable spent gas.
    let poster_gas = evm
        .ext()
        .exec
        .current_poster_charge()
        .map_or(0, |c| c.poster_gas);
    let total_gas_spent = envelope
        .gas_limit()
        .saturating_sub(result.gas.remaining())
        .saturating_sub(result.gas.reservoir());
    let refundable_spent = total_gas_spent.saturating_sub(poster_gas);
    let max_refund_quotient = if evm.config_spec_id().base.enables(SpecId::LONDON) {
        5
    } else {
        2
    };
    let raw_refund = u64::try_from(result.gas.refunded().max(0)).unwrap_or(0);
    let refunded = raw_refund.min(refundable_spent / max_refund_quotient);

    // MultiGas finalization & EIP-7623 calldata floor check.
    let net_gas_used = total_gas_spent.saturating_sub(refunded);
    evm.ext_mut().exec.finalize_multi_gas(total_gas_spent);
    let effective_floor_gas = if evm.feature(EvmFeatures::EIP7623) {
        floor_gas
    } else {
        0
    };
    let used_multi_gas = evm.ext().exec.multi_gas().single_gas(refunded);
    if net_gas_used < effective_floor_gas {
        evm.ext_mut().exec.record_multi_gas(
            ArbResourceKind::L2Calldata,
            effective_floor_gas.saturating_sub(used_multi_gas),
        );
    }
    let tx_gas_used = net_gas_used.max(effective_floor_gas);

    // Caller reimbursement using `settlement_gas_price`.
    if evm.feature(EvmFeatures::FEE_CHARGE) {
        let unused_gas = envelope.gas_limit().saturating_sub(tx_gas_used);
        let refund_wei = U256::from(settlement_gas_price.saturating_mul(u128::from(unused_gas)));
        let _ = ArbHost::incr_balance(evm, caller, refund_wei)?;
    }

    // Beneficiary / fee-account rewards & MultiGas refund.
    reward_beneficiary_nitro(evm, envelope, caller, tx_gas_used)?;

    // `0x68` retryable redeem settlement (`finish_redeem` + `retryable_multi_gas_refund`).
    if let Some(retry) = envelope.as_retryable_redeem() {
        let gas_left = envelope
            .gas_limit()
            .saturating_sub(total_gas_spent)
            .saturating_add(refunded);
        let multi_gas_refund = if retry.gas_fee_cap == evm.block().basefee {
            match multi_gas_price(evm)? {
                Some(mg_cost) => retry
                    .gas_fee_cap
                    .saturating_mul(U256::from(tx_gas_used))
                    .saturating_sub(mg_cost),
                None => U256::ZERO,
            }
        } else {
            U256::ZERO
        };
        ArbRetryableState::new(evm)
            .finish_redeem(retry, result.is_success(), gas_left, multi_gas_refund)
            .map_err(map_retryable_err)?;
    }

    // Reconstruct any `RedeemScheduled` tickets from surviving transaction logs.
    let surviving_logs = evm.logs().to_vec();
    let scheduled = ArbRetryableState::new(evm)
        .scheduled_retryables_from_logs(&surviving_logs)
        .map_err(map_retryable_err)?;
    for retryable in scheduled {
        evm.ext_mut().exec.schedule_retryable(retryable);
    }

    // ApeChain post-transaction yield settlement (`on_tx_end`) before `finalize_transaction`.
    if !evm.ext().skip_beneficiary_reward && evm.ext().exec.ape_yield() {
        ape_on_tx_end(evm)?;
    }

    evm.ext_mut().exec.clear_tx_fee_context();
    let state_gas_spent = result.gas.state_gas_spent().max(0) as u64;

    Ok(TxResultExt {
        status: result.is_success(),
        total_gas_spent,
        state_gas_spent,
        refunded,
        floor_gas: effective_floor_gas,
        stop: result.stop,
        output: result.output,
        created_address: result.created_address,
        ext: ArbitrumTxResultExt::default(),
        ..TxResultExt::default()
    })
}

/// Executes a `0x69` `SubmitRetryable` transaction (`ArbRetryableState::submit_retryable`).
fn execute_submit_retryable_tx(
    req: TxRequest<'_, '_, ArbitrumEvmTypes, ArbitrumSubmitRetryableTx>,
) -> HandlerResult<TxResult<ArbitrumEvmTypes>> {
    let evm = req.host;
    let envelope = req.envelope;
    let caller = req.tx.signer();
    let submit = req.tx.inner();

    evm.ext_mut().reset_for_next_tx();
    *evm.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price: submit.gas_fee_cap,
        chain_id: U256::from(evm.version().chain_id),
        ext: ArbitrumTxEnvExt::from_envelope(envelope),
        ..TxEnvExt::default()
    };

    let outcome = ArbRetryableState::new(evm)
        .submit_retryable(submit)
        .map_err(map_retryable_err)?;
    evm.ext_mut().exec.clear_tx_fee_context();

    let mut tx_result = match outcome {
        SubmitRetryableOutcome::Success {
            ticket_id,
            gas_used,
            scheduled,
        } => {
            if let Some(scheduled) = scheduled {
                evm.ext_mut().exec.schedule_retryable(scheduled);
            }
            TxResultExt {
                status: true,
                total_gas_spent: gas_used,
                stop: InstrStop::Return,
                output: Bytes::copy_from_slice(ticket_id.as_slice()),
                ..TxResultExt::default()
            }
        }
        SubmitRetryableOutcome::Halt { reason } => match reason {
            SubmitRetryableHalt::OutOfFunds => TxResultExt {
                status: false,
                total_gas_spent: 0,
                stop: InstrStop::OutOfFunds,
                ..TxResultExt::default()
            },
            SubmitRetryableHalt::SubmissionFeeTooLow(msg) => TxResultExt {
                status: false,
                total_gas_spent: 0,
                stop: InstrStop::PrecompileError,
                ext: ArbitrumTxResultExt {
                    precompile_error_context: Some(msg),
                },
                ..TxResultExt::default()
            },
        },
    };

    if !evm.ext().skip_beneficiary_reward && evm.ext().exec.ape_yield() {
        ape_on_tx_end(evm)?;
    }

    // Ensure `tx_result` keeps default refund/floor invariants.
    tx_result.refunded = 0;
    tx_result.floor_gas = 0;
    Ok(tx_result)
}

/// Builds the Arbitrum [`TxRegistry`] for `spec`.
pub fn arbitrum_tx_registry(
    spec: ArbitrumSpecId,
) -> TxRegistry<ArbitrumEvmTypes, TxResult<ArbitrumEvmTypes>> {
    if spec.is_classic() {
        return TxRegistry::new()
            .with_handler(
                0x00,
                ArbitrumTxEnvelope::as_legacy,
                handler(
                    |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, TxLegacy>| {
                        validate_classic_tx(req.host, req.envelope, req.tx.inner())
                    },
                    |req, ()| execute_classic_legacy_tx(req),
                ),
            )
            .with_handler(
                0x01,
                ArbitrumTxEnvelope::as_eip2930,
                handler(
                    |_| Err(reject_classic_non_legacy_tx()),
                    |_, ()| Err(reject_classic_non_legacy_tx()),
                ),
            )
            .with_handler(
                0x02,
                ArbitrumTxEnvelope::as_eip1559,
                handler(
                    |_| Err(reject_classic_non_legacy_tx()),
                    |_, ()| Err(reject_classic_non_legacy_tx()),
                ),
            )
            .with_handler(
                0x03,
                ArbitrumTxEnvelope::as_eip4844,
                handler(
                    |_| Err(reject_classic_non_legacy_tx()),
                    |_, ()| Err(reject_classic_non_legacy_tx()),
                ),
            )
            .with_handler(
                0x04,
                ArbitrumTxEnvelope::as_eip7702,
                handler(
                    |_| Err(reject_classic_non_legacy_tx()),
                    |_, ()| Err(reject_classic_non_legacy_tx()),
                ),
            )
            .with_handler(
                ARBITRUM_RETRY_TX_TYPE,
                ArbitrumTxEnvelope::as_retryable_redeem,
                handler(
                    |_| Err(reject_classic_non_legacy_tx()),
                    |_, ()| Err(reject_classic_non_legacy_tx()),
                ),
            )
            .with_handler(
                ARBITRUM_SUBMIT_RETRYABLE_TX_TYPE,
                ArbitrumTxEnvelope::as_submit_retryable,
                handler(
                    |_| Err(reject_classic_non_legacy_tx()),
                    |_, ()| Err(reject_classic_non_legacy_tx()),
                ),
            );
    }

    let base = spec.base;
    let mut registry = TxRegistry::new()
        .with_handler(
            0x00,
            ArbitrumTxEnvelope::as_legacy,
            handler(
                |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, TxLegacy>| {
                    prepare_nitro_tx(req.host, req.tx.signer(), req.envelope, false, false)
                },
                |req, prepared| execute_prepared_nitro_tx(req.host, req.envelope, prepared),
            ),
        )
        .with_handler(
            ARBITRUM_RETRY_TX_TYPE,
            ArbitrumTxEnvelope::as_retryable_redeem,
            handler(
                |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, ArbitrumRetryTx>| {
                    prepare_nitro_tx(req.host, req.tx.signer(), req.envelope, false, false)
                },
                |req, prepared| execute_prepared_nitro_tx(req.host, req.envelope, prepared),
            ),
        )
        .with_handler(
            ARBITRUM_SUBMIT_RETRYABLE_TX_TYPE,
            ArbitrumTxEnvelope::as_submit_retryable,
            handler(
                |_req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, ArbitrumSubmitRetryableTx>| Ok(()),
                |req, ()| execute_submit_retryable_tx(req),
            ),
        );

    if base.enables(SpecId::BERLIN) {
        registry.register(
            0x01,
            ArbitrumTxEnvelope::as_eip2930,
            handler(
                |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, TxEip2930>| {
                    prepare_nitro_tx(req.host, req.tx.signer(), req.envelope, true, false)
                },
                |req, prepared| execute_prepared_nitro_tx(req.host, req.envelope, prepared),
            ),
        );
    }
    if base.enables(SpecId::LONDON) {
        registry.register(
            0x02,
            ArbitrumTxEnvelope::as_eip1559,
            handler(
                |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, TxEip1559>| {
                    prepare_nitro_tx(req.host, req.tx.signer(), req.envelope, true, true)
                },
                |req, prepared| execute_prepared_nitro_tx(req.host, req.envelope, prepared),
            ),
        );
    }
    if base.enables(SpecId::CANCUN) {
        registry.register(
            0x03,
            ArbitrumTxEnvelope::as_eip4844,
            handler(
                |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, TxEip4844Variant>| {
                    prepare_nitro_tx(req.host, req.tx.signer(), req.envelope, true, true)
                },
                |req, prepared| execute_prepared_nitro_tx(req.host, req.envelope, prepared),
            ),
        );
    }
    if base.enables(SpecId::PRAGUE) {
        registry.register(
            0x04,
            ArbitrumTxEnvelope::as_eip7702,
            handler(
                |req: &mut TxRequest<'_, '_, ArbitrumEvmTypes, LazyTxEip7702>| {
                    prepare_nitro_tx(req.host, req.tx.signer(), req.envelope, true, true)
                },
                |req, prepared| execute_prepared_nitro_tx(req.host, req.envelope, prepared),
            ),
        );
    }

    registry
}

fn ape_create_hook_impl(evm: &mut Evm<'_, ArbitrumEvmTypes>, address: Address) -> DbResult<()> {
    ape_on_create(evm, address)
}

fn ape_selfdestruct_hook_impl(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
    address: Address,
) -> DbResult<()> {
    ape_on_selfdestruct(evm, address)
}

/// Constructs an Arbitrum [`Evm`] configured with [`ArbitrumRunner`], Stylus `0xef`
/// dispatch, and ApeChain lifecycle hooks.
pub fn new_arbitrum_evm<'db>(
    spec: ArbitrumSpecId,
    config: ExecutionConfig<ArbitrumEvmTypes>,
    mut block: BlockEnv<ArbitrumEvmTypes>,
    registry: TxRegistry<ArbitrumEvmTypes, TxResult<ArbitrumEvmTypes>>,
    db: impl DynDatabase + 'db,
    precompiles: impl PrecompileProvider<ArbitrumEvmTypes> + 'db,
    mut exec: ArbitrumExecutionContext,
) -> Evm<'db, ArbitrumEvmTypes> {
    if spec.is_classic() {
        exec.set_current_l2_context(block.number, 0);
        exec.set_current_arbos_version(0);
        exec.set_ape_yield(false);
        block.beneficiary = Address::ZERO;
        block.difficulty = U256::from(2_500_000_000_000_000u64);
        block.prevrandao = U256::ZERO;
        block.basefee = U256::ZERO;
    }
    let configured_spec_and_band = spec.is_classic().then_some((spec, 0));
    let mut evm = Evm::new_with_execution_config(config, spec, block, registry, db, precompiles)
        .with_ext(ArbitrumEvmExt {
            exec,
            frame_caller_stack: Vec::new(),
            skip_beneficiary_reward: false,
            configured_spec_and_band,
            base_state_snapshot: None,
            stylus_dispatcher: Some(execute_stylus_instruction),
            ape_create_hook: Some(ape_create_hook_impl),
            ape_selfdestruct_hook: Some(ape_selfdestruct_hook_impl),
            stylus_trace_sink: None,
        });
    evm.set_interpreter_runner(ArbitrumRunner);
    evm
}
