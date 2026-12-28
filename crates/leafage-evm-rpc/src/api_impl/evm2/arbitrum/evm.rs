//! Per-transaction `evm2` configuration and state-restoration helpers for Arbitrum RPC.

use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::ChainCfg;
use alloy::primitives::{Address, B256, U256};
use evm2::{
    env::BlockEnvExt, registry::HandlerResult, Evm, EvmFeatures, ExecutionConfig, SpecId, Version,
};
use leafage_evm_chains::arbitrum::{
    arbos_state::evm2_arbos,
    evm2::{
        apply_arbitrum_spec_version_adjustments, arbitrum_execution_config, arbitrum_tx_registry,
        ensure_read_only_base_snapshot, precompile_band, tx::ArbitrumTxEnvelope,
        ArbitrumEvm2Precompiles, ArbitrumEvmTypes, ArbitrumSpecId,
    },
    precompile::ArbitrumPrecompileEnv,
    ArbitrumEvmConfig, ArbitrumExecutionMode, ArbitrumHardfork,
};

pub(crate) type ArbitrumEvm2ApiImpl<DB> = ApiImpl<DB, ArbitrumHardfork, ArbitrumEvmConfig>;

pub(crate) fn build_precompile_env(
    tx: &ArbitrumTxEnvelope,
    arbos_version: u64,
    custom_cfg: Option<&ArbitrumEvmConfig>,
) -> ArbitrumPrecompileEnv {
    let retryable = tx.as_retryable_redeem();
    let execution_mode = custom_cfg.map(|c| c.execution_mode).unwrap_or_default();
    let is_classic = execution_mode == ArbitrumExecutionMode::Classic;
    ArbitrumPrecompileEnv {
        execution_mode,
        classic_modexp_upgrades: custom_cfg.and_then(|c| c.classic_modexp_upgrades),
        classic_builtin_upgrades: custom_cfg.and_then(|c| c.classic_builtin_upgrades),
        current_arbos_version: if is_classic { 0 } else { arbos_version },
        current_tx_l1_gas_fees: U256::ZERO,
        current_tx_l1_gas_units: 0,
        current_l1_block_number: tx.context.current_l1_block_number,
        current_retryable_ticket: retryable
            .map(|r| r.ticket_id)
            .filter(|id| *id != B256::ZERO),
        current_refund_to: retryable.map(|r| r.refund_to),
        allow_debug_precompiles: custom_cfg.is_some_and(|cfg| cfg.allow_debug_precompiles),
        ape_yield: !is_classic && custom_cfg.is_some_and(|cfg| cfg.ape_yield),
        current_chain_config: custom_cfg.and_then(ArbitrumEvmConfig::chain_config_bytes),
    }
}

pub(crate) fn build_arbitrum_version(
    cfg: &ChainCfg<ArbitrumHardfork>,
    custom_cfg: Option<&ArbitrumEvmConfig>,
    tx: Option<&ArbitrumTxEnvelope>,
    arbos_version: u64,
    eip7623_enabled: bool,
) -> (ArbitrumSpecId, Version) {
    let is_classic = custom_cfg.is_some_and(|c| c.execution_mode == ArbitrumExecutionMode::Classic);
    let ape_yield = !is_classic && custom_cfg.is_some_and(|c| c.ape_yield);

    let (spec, base_spec) = if is_classic {
        (ArbitrumSpecId::classic(), SpecId::BERLIN)
    } else {
        let hardfork = if arbos_version != 0 {
            ArbitrumHardfork::from_arbos_version(arbos_version)
        } else {
            cfg.spec
        };
        (
            ArbitrumSpecId::nitro(hardfork, arbos_version, ape_yield),
            SpecId::from(hardfork),
        )
    };

    let mut version = Version::new(base_spec);
    cfg.apply(&mut version);

    // Nitro exempts Arbitrum from Ethereum's implicit EIP-7825 cap; keep an
    // explicitly configured RPC cap (`0` / `None` means unlimited) plus `rpc_posting_gas`.
    let rpc_posting_gas = tx.map_or(0, |t| t.context.rpc_posting_gas);
    let base_cap = cfg
        .tx_gas_limit_cap
        .filter(|&cap| cap != 0)
        .unwrap_or(u64::MAX);
    version.tx_gas_limit_cap = base_cap.saturating_add(rpc_posting_gas);
    if version.feature(EvmFeatures::EIP8037) {
        version.tx_total_gas_cap = version.tx_gas_limit_cap;
    }

    if !is_classic {
        version.features.set(EvmFeatures::EIP7623, eip7623_enabled);
        if let Some(tx) = tx {
            if tx.is_retryable_redeem() {
                version.features.remove(
                    EvmFeatures::BALANCE_CHECK | EvmFeatures::NONCE_CHECK | EvmFeatures::EIP3607,
                );
                if tx.is_zero_gas_price_retryable() {
                    version.features.remove(EvmFeatures::BASE_FEE_CHECK);
                }
            }
        }
    }

    apply_arbitrum_spec_version_adjustments(spec, &mut version);
    (spec, version)
}

pub(crate) fn build_arbitrum_version_and_config(
    cfg: &ChainCfg<ArbitrumHardfork>,
    custom_cfg: Option<&ArbitrumEvmConfig>,
    tx: Option<&ArbitrumTxEnvelope>,
    arbos_version: u64,
    eip7623_enabled: bool,
) -> (ArbitrumSpecId, ExecutionConfig<ArbitrumEvmTypes>) {
    let (spec, version) =
        build_arbitrum_version(cfg, custom_cfg, tx, arbos_version, eip7623_enabled);
    (spec, arbitrum_execution_config(spec, version))
}

/// Restores `evm.block()` and `skip_beneficiary_reward` when dropped so a single
/// [`Evm`] instance can execute mixed priced/unpriced/L1-numbered transactions
/// without leaking block or fee-skip overrides into subsequent calls.
pub(crate) struct ArbitrumEvmRunGuard<'a, 'db> {
    pub evm: &'a mut Evm<'db, ArbitrumEvmTypes>,
    saved_block: Option<BlockEnvExt>,
    saved_skip_beneficiary: bool,
}

impl Drop for ArbitrumEvmRunGuard<'_, '_> {
    fn drop(&mut self) {
        if let Some(saved_block) = self.saved_block {
            self.evm.set_block(saved_block);
        }
        self.evm.ext_mut().skip_beneficiary_reward = self.saved_skip_beneficiary;
    }
}

/// Prepares `evm` to execute `tx`, reading live ArbOS version and EIP-7623 feature
/// flags from `evm.state_mut()` (O(1) from `overlay_db` cache after the first read),
/// taking the zero-allocation `within_spec` fast path whenever `(spec, precompile_band)`
/// matches, and returning an RAII guard that restores the L2 `BlockEnvExt` on drop.
pub(crate) fn prepare_evm_for_tx<'a, 'db>(
    cfg: &ChainCfg<ArbitrumHardfork>,
    custom_cfg: Option<&ArbitrumEvmConfig>,
    evm: &'a mut Evm<'db, ArbitrumEvmTypes>,
    tx: &ArbitrumTxEnvelope,
    skip_beneficiary_reward: bool,
) -> HandlerResult<ArbitrumEvmRunGuard<'a, 'db>> {
    let saved_block = *evm.block();
    let saved_skip_beneficiary = evm.ext().skip_beneficiary_reward;
    let is_classic = custom_cfg.is_some_and(|c| c.execution_mode == ArbitrumExecutionMode::Classic);
    let ape_yield = !is_classic && custom_cfg.is_some_and(|c| c.ape_yield);

    let (arbos_version, eip7623_enabled) = if is_classic {
        (0, false)
    } else if skip_beneficiary_reward {
        let snap = ensure_read_only_base_snapshot(evm)?;
        (snap.arbos_version, snap.eip7623_enabled)
    } else {
        evm.ext_mut().base_state_snapshot = None;
        let ver = evm2_arbos::try_arbos_version(evm.state_mut())?;
        let eip7623 = evm2_arbos::try_is_calldata_price_increase_enabled(evm.state_mut(), ver)?;
        (ver, eip7623)
    };

    let l2_number = saved_block.number;
    let l2_basefee = saved_block.basefee.saturating_to::<u64>();

    let mut tx_block = saved_block;
    if is_classic {
        tx_block.beneficiary = Address::ZERO;
        tx_block.difficulty = U256::from(2_500_000_000_000_000u64);
        tx_block.prevrandao = U256::ZERO;
        tx_block.basefee = U256::ZERO;
        evm.ext_mut().exec.set_current_l2_context(l2_number, 0);
        evm.ext_mut().exec.set_current_arbos_version(0);
        evm.ext_mut().exec.set_ape_yield(false);
    } else {
        evm.ext_mut()
            .exec
            .set_current_l2_context(l2_number, l2_basefee);
        evm.ext_mut().exec.set_current_arbos_version(arbos_version);
        evm.ext_mut().exec.set_ape_yield(ape_yield);

        if tx.context.current_l1_block_number != 0 {
            tx_block.number = U256::from(tx.context.current_l1_block_number);
        }
        if tx.effective_gas_price_at(u128::from(l2_basefee)) == 0 {
            tx_block.basefee = U256::ZERO;
        }
        tx_block.difficulty = U256::ONE;
        tx_block.prevrandao = U256::ONE;
    }

    let effective_arbos_for_fork = if !is_classic && tx.context.current_arbos_version != 0 {
        tx.context.current_arbos_version
    } else {
        arbos_version
    };
    let (target_spec, target_version) = build_arbitrum_version(
        cfg,
        custom_cfg,
        Some(tx),
        effective_arbos_for_fork,
        eip7623_enabled,
    );
    let target_band = precompile_band(is_classic, arbos_version);
    let block_changed = tx_block != saved_block;

    if evm.ext().configured_spec_and_band == Some((target_spec, target_band)) {
        let cur = evm.version();
        let same_version = cur.features == target_version.features
            && cur.chain_id == target_version.chain_id
            && cur.tx_gas_limit_cap == target_version.tx_gas_limit_cap
            && cur.tx_total_gas_cap == target_version.tx_total_gas_cap
            && cur.max_code_size == target_version.max_code_size
            && cur.max_initcode_size == target_version.max_initcode_size
            && cur.max_blobs_per_tx == target_version.max_blobs_per_tx;
        if same_version {
            if block_changed {
                evm.set_block(tx_block);
            }
        } else {
            evm.set_block_and_execution_config_within_spec(
                tx_block,
                arbitrum_execution_config(target_spec, target_version),
            );
        }
    } else {
        let precompile_env = build_precompile_env(tx, arbos_version, custom_cfg);
        evm.set_block_and_execution_config(
            tx_block,
            arbitrum_execution_config(target_spec, target_version),
            target_spec,
            arbitrum_tx_registry(target_spec),
            ArbitrumEvm2Precompiles::new(precompile_env),
        );
        evm.ext_mut().configured_spec_and_band = Some((target_spec, target_band));
    }

    evm.ext_mut().skip_beneficiary_reward = skip_beneficiary_reward;

    Ok(ArbitrumEvmRunGuard {
        evm,
        saved_block: block_changed.then_some(saved_block),
        saved_skip_beneficiary,
    })
}
