//! `L1BlockInfo` loading and operator-fee refund helpers for `evm2`.
//!
//! Reuses [`op_revm::L1BlockInfo`] directly as the single source of truth for
//! OP L1 data-fee and operator-fee formulas while reading `L1_BLOCK_CONTRACT`
//! (`0x4200000000000000000000000000000000000015`) via untracked `evm2` state reads
//! so `L1_BLOCK_CONTRACT` stays cold in the transaction's EIP-2929 journal.

use super::OpEvmTypes;
use alloy::primitives::U256;
use evm2::{
    evm::{DbResult, State},
    Evm,
};
use leafage_evm_types::OpSpecId;
use op_revm::{
    constants::{
        BASE_FEE_SCALAR_OFFSET, BLOB_BASE_FEE_SCALAR_OFFSET, DA_FOOTPRINT_GAS_SCALAR_OFFSET,
        DA_FOOTPRINT_GAS_SCALAR_SLOT, ECOTONE_L1_BLOB_BASE_FEE_SLOT, ECOTONE_L1_FEE_SCALARS_SLOT,
        EMPTY_SCALARS, L1_BASE_FEE_SLOT, L1_BLOCK_CONTRACT, L1_OVERHEAD_SLOT, L1_SCALAR_SLOT,
        OPERATOR_FEE_CONSTANT_OFFSET, OPERATOR_FEE_JOVIAN_MULTIPLIER, OPERATOR_FEE_SCALARS_SLOT,
        OPERATOR_FEE_SCALAR_DECIMAL, OPERATOR_FEE_SCALAR_OFFSET,
    },
    L1BlockInfo,
};

/// Fetches [`L1BlockInfo`] from `state` using non-warming untracked reads,
/// respecting accepted overlay writes and `state_override`s without marking
/// `L1_BLOCK_CONTRACT` warm in the EIP-2929 journal.
pub fn fetch_l1_block_info_evm2(
    state: &mut State<'_>,
    l2_block: U256,
    spec_id: OpSpecId,
) -> DbResult<L1BlockInfo> {
    // Read storage directly via `storage_slot_untracked` without calling `account_info_untracked`
    // first: in `evm2`, `InMemoryDB::insert_account_storage` populates `cache.storage` without
    // creating an `AccountInfo`, and `account_info_untracked` would cache `None` in `State`'s
    // outer `overlay_db`, suppressing backing `get_storage` reads. Skipping the unused account
    // read also saves one DB account lookup per request while preserving wipe/overlay semantics.
    let mut out = L1BlockInfo {
        l2_block: Some(l2_block),
        l1_base_fee: state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &L1_BASE_FEE_SLOT)?,
        ..Default::default()
    };

    if !spec_id.is_enabled_in(OpSpecId::ECOTONE) {
        out.l1_base_fee_scalar =
            state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &L1_SCALAR_SLOT)?;
        out.l1_fee_overhead =
            Some(state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &L1_OVERHEAD_SLOT)?);
        return Ok(out);
    }

    out.l1_blob_base_fee =
        Some(state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &ECOTONE_L1_BLOB_BASE_FEE_SLOT)?);
    let l1_fee_scalars = state
        .storage_slot_untracked(&L1_BLOCK_CONTRACT, &ECOTONE_L1_FEE_SCALARS_SLOT)?
        .to_be_bytes::<32>();

    out.l1_base_fee_scalar =
        U256::from_be_slice(&l1_fee_scalars[BASE_FEE_SCALAR_OFFSET..BASE_FEE_SCALAR_OFFSET + 4]);
    let l1_blob_base_fee_scalar = U256::from_be_slice(
        &l1_fee_scalars[BLOB_BASE_FEE_SCALAR_OFFSET..BLOB_BASE_FEE_SCALAR_OFFSET + 4],
    );
    out.l1_blob_base_fee_scalar = Some(l1_blob_base_fee_scalar);

    out.empty_ecotone_scalars = l1_blob_base_fee_scalar.is_zero()
        && l1_fee_scalars[BASE_FEE_SCALAR_OFFSET..BLOB_BASE_FEE_SCALAR_OFFSET + 4] == EMPTY_SCALARS;
    if out.empty_ecotone_scalars {
        out.l1_fee_overhead =
            Some(state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &L1_OVERHEAD_SLOT)?);
    }

    if spec_id.is_enabled_in(OpSpecId::ISTHMUS) {
        let operator_fee_scalars = state
            .storage_slot_untracked(&L1_BLOCK_CONTRACT, &OPERATOR_FEE_SCALARS_SLOT)?
            .to_be_bytes::<32>();
        out.operator_fee_scalar = Some(U256::from_be_slice(
            &operator_fee_scalars[OPERATOR_FEE_SCALAR_OFFSET..OPERATOR_FEE_SCALAR_OFFSET + 4],
        ));
        out.operator_fee_constant = Some(U256::from_be_slice(
            &operator_fee_scalars[OPERATOR_FEE_CONSTANT_OFFSET..OPERATOR_FEE_CONSTANT_OFFSET + 8],
        ));
    }

    if spec_id.is_enabled_in(OpSpecId::JOVIAN) {
        let da_slot = if spec_id.is_enabled_in(OpSpecId::ISTHMUS)
            && DA_FOOTPRINT_GAS_SCALAR_SLOT == OPERATOR_FEE_SCALARS_SLOT
        {
            // Note: `op-revm` reads `DA_FOOTPRINT_GAS_SCALAR_SLOT` via `db.storage(...)` too;
            // call `storage_slot_untracked` so DB read behavior and error propagation match 1:1.
            state
                .storage_slot_untracked(&L1_BLOCK_CONTRACT, &DA_FOOTPRINT_GAS_SCALAR_SLOT)?
                .to_be_bytes::<32>()
        } else {
            state
                .storage_slot_untracked(&L1_BLOCK_CONTRACT, &DA_FOOTPRINT_GAS_SCALAR_SLOT)?
                .to_be_bytes::<32>()
        };
        out.da_footprint_gas_scalar = Some(u16::from_be_bytes([
            da_slot[DA_FOOTPRINT_GAS_SCALAR_OFFSET],
            da_slot[DA_FOOTPRINT_GAS_SCALAR_OFFSET + 1],
        ]));
    }

    Ok(out)
}

/// Returns a clean per-transaction [`L1BlockInfo`] (`tx_l1_cost == None`):
/// - For `read_only == true` (`eth_call`, `eth_multiCall`, `contractMultiCall`, `estimateGas`),
///   caches the clean snapshot on `OpEvmExt` once per `(l2_block, spec_id)` and clones a fresh
///   working copy for each call so `tx_l1_cost` never leaks across subcalls.
/// - For `read_only == false` (`simulateTransactions`, `pre_traceMany`, committed block replay),
///   invalidates any cached read-only snapshot and fetches fresh from the accepted overlay so
///   mid-simulation updates to `L1_BLOCK_CONTRACT` take effect immediately.
pub fn prepare_tx_l1_block_info(
    evm: &mut Evm<'_, OpEvmTypes>,
    spec_id: OpSpecId,
    read_only: bool,
) -> DbResult<L1BlockInfo> {
    let l2_block = evm.block().number;
    if read_only {
        if let Some((cached_block, cached_spec, ref info)) = evm.ext().read_only_l1_block_info {
            if cached_block == l2_block && cached_spec == spec_id {
                let mut copy = info.clone();
                copy.clear_tx_l1_cost();
                return Ok(copy);
            }
        }
        let fetched = fetch_l1_block_info_evm2(evm.state_mut(), l2_block, spec_id)?;
        evm.ext_mut().read_only_l1_block_info = Some((l2_block, spec_id, fetched.clone()));
        return Ok(fetched);
    }

    evm.ext_mut().read_only_l1_block_info = None;
    fetch_l1_block_info_evm2(evm.state_mut(), l2_block, spec_id)
}

/// Operator fee refund for a settled non-deposit transaction (`charge(gas_limit) - charge(gas_used)`).
///
/// Mirrors `op_revm::L1BlockInfo::operator_fee_refund` verbatim: computed from the rounded
/// limit and used-gas charges regardless of whether `enveloped_tx` is empty, preserving
/// Isthmus integer-division rounding and Jovian `x100` scaling.
#[inline]
pub fn operator_fee_refund_for_gas(
    info: &L1BlockInfo,
    gas_limit: u64,
    gas_used: u64,
    spec_id: OpSpecId,
) -> U256 {
    if !spec_id.is_enabled_in(OpSpecId::ISTHMUS) {
        return U256::ZERO;
    }
    let charge_at = |gas: u64| -> U256 {
        let Some(scalar) = info.operator_fee_scalar else {
            return U256::ZERO;
        };
        let Some(constant) = info.operator_fee_constant else {
            return U256::ZERO;
        };
        let gas = U256::from(gas);
        let product = if spec_id.is_enabled_in(OpSpecId::JOVIAN) {
            gas.saturating_mul(scalar)
                .saturating_mul(U256::from(OPERATOR_FEE_JOVIAN_MULTIPLIER))
        } else {
            gas.saturating_mul(scalar) / U256::from(OPERATOR_FEE_SCALAR_DECIMAL)
        };
        product.saturating_add(constant)
    };

    charge_at(gas_limit).saturating_sub(charge_at(gas_used))
}
