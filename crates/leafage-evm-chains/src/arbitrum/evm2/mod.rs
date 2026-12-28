//! `evm2` execution engine support for Arbitrum Nitro, ApeChain, and Arbitrum Classic.

pub mod classic;
pub mod handler;
pub mod inspector;
pub mod instructions;
pub mod multigas;
pub mod precompile;
pub mod stylus;
pub mod tx;

#[cfg(test)]
mod tests;

pub use self::handler::{arbitrum_tx_registry, new_arbitrum_evm};
pub use self::inspector::{ArbitrumInspector, ArbitrumRunner};
pub use self::precompile::{precompile_band, ArbitrumEvm2Precompiles};
use self::tx::ArbitrumTxEnvelope;
use crate::arbitrum::{
    arbos_state::{self, evm2_arbos, ArbPricing},
    evm::ArbitrumExecutionContext,
    hardforks::ArbitrumHardfork,
};
use alloy::primitives::{Address, B256};
use evm2::{
    evm::DbResult,
    interpreter::{Gas, InterpreterState, Result as InstrResult},
    registry::HandlerError,
    Evm, EvmConfig, EvmConfigSelector, EvmFeatures, EvmTypesHost, ExecutionConfig, OpcodeConfig,
    SpecId, Version,
};
use leafage_evm_types::evm2::RpcHalt;
use std::fmt;

/// `ArbitrumSpecId::custom` tier 0: Fast Nitro (`arbos_version < 60 && !ape_yield`).
/// Overrides only `GASPRICE`, `BLOCKHASH`, `RETURN`, and `0xef` (`stylus_entry`).
pub const CUSTOM_FAST_NITRO: u8 = 0;

/// `ArbitrumSpecId::custom` tier 1: Metered Nitro (`arbos_version >= 60 || ape_yield`).
/// Adds ArbOS 60+ `ArbMultiGas` instruction metering and ApeChain `CREATE`/`SELFDESTRUCT` hooks.
pub const CUSTOM_METERED_NITRO: u8 = 1;

/// `ArbitrumSpecId::custom` tier 2: Arbitrum Classic (`SpecId::BERLIN`).
pub const CUSTOM_CLASSIC: u8 = 2;

/// Composite `evm2` specification ID pairing an Ethereum base [`SpecId`] with
/// one of Arbitrum's three static opcode dispatch tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArbitrumSpecId {
    pub base: SpecId,
    pub custom: u8,
}

impl Default for ArbitrumSpecId {
    fn default() -> Self {
        Self {
            base: SpecId::OSAKA,
            custom: CUSTOM_FAST_NITRO,
        }
    }
}

impl ArbitrumSpecId {
    #[inline]
    pub fn nitro(hardfork: ArbitrumHardfork, arbos_version: u64, ape_yield: bool) -> Self {
        Self {
            base: SpecId::from(hardfork),
            custom: if arbos_version >= 60 || ape_yield {
                CUSTOM_METERED_NITRO
            } else {
                CUSTOM_FAST_NITRO
            },
        }
    }

    #[inline]
    pub const fn classic() -> Self {
        Self {
            base: SpecId::BERLIN,
            custom: CUSTOM_CLASSIC,
        }
    }

    #[inline]
    pub const fn is_classic(self) -> bool {
        self.custom == CUSTOM_CLASSIC
    }

    #[inline]
    pub const fn is_metered(self) -> bool {
        self.custom == CUSTOM_METERED_NITRO
    }
}

impl From<ArbitrumSpecId> for SpecId {
    #[inline]
    fn from(spec: ArbitrumSpecId) -> Self {
        spec.base
    }
}

/// Arbitrum-specific per-transaction metadata mirrored into `evm.tx_env().ext`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArbitrumTxEnvExt {
    pub tx_type: u8,
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: Option<u128>,
    pub omit_priority_fee: bool,
    pub aliases_caller: bool,
    pub classic_block_number: Option<u64>,
    pub classic_l1_block_number: Option<u64>,
    pub current_l1_block_number: u64,
    pub current_arbos_version: u64,
    pub current_retryable_ticket: Option<B256>,
    pub current_refund_to: Option<Address>,
    pub rpc_posting_gas: u64,
    pub gas_estimation: bool,
}

impl ArbitrumTxEnvExt {
    pub fn from_envelope(tx: &ArbitrumTxEnvelope) -> Self {
        use alloy::consensus::Transaction as _;
        use alloy::eips::eip2718::Typed2718 as _;
        let retryable = tx.as_retryable_redeem();
        Self {
            tx_type: tx.ty(),
            max_fee_per_gas: tx.max_fee_per_gas(),
            max_priority_fee_per_gas: tx.max_priority_fee_per_gas(),
            omit_priority_fee: tx.omit_priority_fee,
            aliases_caller: tx.aliases_caller,
            classic_block_number: tx.context.classic_block_number,
            classic_l1_block_number: tx.context.classic_l1_block_number,
            current_l1_block_number: tx.context.current_l1_block_number,
            current_arbos_version: tx.context.current_arbos_version,
            current_retryable_ticket: retryable.map(|r| r.ticket_id),
            current_refund_to: retryable.map(|r| r.refund_to),
            rpc_posting_gas: tx.context.rpc_posting_gas,
            gas_estimation: tx.context.gas_estimation,
        }
    }

    #[inline]
    pub fn effective_gas_price_at(&self, basefee: u128) -> u128 {
        let fixed_price = matches!(self.tx_type, 0x00 | 0x01);
        if fixed_price || self.omit_priority_fee {
            self.max_fee_per_gas
        } else {
            let tip = self.max_priority_fee_per_gas.unwrap_or(0);
            self.max_fee_per_gas.min(basefee.saturating_add(tip))
        }
    }

    #[inline]
    pub fn nitro_message_gas_price(&self, basefee: u128) -> u128 {
        let fixed_price = matches!(self.tx_type, 0x00 | 0x01);
        if fixed_price {
            return self.max_fee_per_gas;
        }
        match self.max_priority_fee_per_gas {
            None => self.max_fee_per_gas.min(basefee),
            Some(tip) => self.max_fee_per_gas.min(basefee.saturating_add(tip)),
        }
    }
}

/// Arbitrum transaction result extension carrying `PrecompileErrorWithContext` halt strings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArbitrumTxResultExt {
    pub precompile_error_context: Option<String>,
}

impl RpcHalt for ArbitrumTxResultExt {
    fn halt_text(result: &evm2::TxResultExt<Self>) -> String {
        match &result.ext.precompile_error_context {
            Some(ctx) => format!("PrecompileErrorWithContext({ctx:?})"),
            None => leafage_evm_types::evm2::halt_text(result.stop).into_owned(),
        }
    }
}

/// Arbitrum-specific transaction validation errors carried in `HandlerError::External`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArbitrumInvalidTransaction {
    OverflowPaymentInTransaction,
}

impl fmt::Display for ArbitrumInvalidTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OverflowPaymentInTransaction => f.write_str("overflow payment in transaction"),
        }
    }
}

impl std::error::Error for ArbitrumInvalidTransaction {}

impl From<ArbitrumInvalidTransaction> for HandlerError {
    #[inline]
    fn from(err: ArbitrumInvalidTransaction) -> Self {
        Self::external(err)
    }
}

pub(crate) type StylusDispatcherFn =
    fn(&mut Gas, &mut InterpreterState<'_, '_, ArbitrumEvmTypes>) -> InstrResult;
pub(crate) type ApeAddressHookFn = fn(&mut Evm<'_, ArbitrumEvmTypes>, Address) -> DbResult<()>;

/// Cached ArbOS state for read-only calls sharing an immutable `overlay_db`.
///
/// Populated lazily on the first read-only call of a reused [`Evm`] and cleared
/// whenever a committing transaction runs (`skip_beneficiary_reward == false`).
#[derive(Clone, Copy, Debug)]
pub struct ArbitrumBaseStateSnapshot {
    pub arbos_version: u64,
    pub eip7623_enabled: bool,
    pub network_fee_account: Address,
    pub pricing: Option<ArbPricing>,
}

/// Instance-level Arbitrum execution state stored on `evm2::Evm<ArbitrumEvmTypes>`.
#[derive(Clone)]
pub struct ArbitrumEvmExt {
    pub exec: ArbitrumExecutionContext,
    /// Active interpreter frame callers (excluding current frame), feeding `current_call`.
    pub(crate) frame_caller_stack: Vec<Address>,
    /// Skip post-tx `reward_beneficiary` and `ape_on_tx_end` on discarded read-only calls.
    pub skip_beneficiary_reward: bool,
    /// `(ArbitrumSpecId, precompile_band)` currently installed on the `Evm` instance,
    /// allowing RPC reuse to take `set_block_and_execution_config_within_spec` when unchanged.
    pub configured_spec_and_band: Option<(ArbitrumSpecId, u8)>,
    /// Read-only ArbOS pricing & feature snapshot across non-committing subcalls.
    pub base_state_snapshot: Option<ArbitrumBaseStateSnapshot>,
    /// Pluggable Stylus `0xef` dispatcher installed when creating an Arbitrum `Evm`.
    pub(crate) stylus_dispatcher: Option<StylusDispatcherFn>,
    /// Pluggable ApeChain `on_create` / `on_selfdestruct` hooks installed when `ape_yield` is active.
    pub(crate) ape_create_hook: Option<ApeAddressHookFn>,
    pub(crate) ape_selfdestruct_hook: Option<ApeAddressHookFn>,
    /// Transient pointer to the active [`ArbitrumInspector`] for Stylus synthetic `SSTORE` steps.
    pub(crate) stylus_trace_sink: Option<inspector::StylusTraceSinkPtr>,
}

impl Default for ArbitrumEvmExt {
    fn default() -> Self {
        Self {
            exec: ArbitrumExecutionContext::default(),
            frame_caller_stack: Vec::new(),
            skip_beneficiary_reward: false,
            configured_spec_and_band: None,
            base_state_snapshot: None,
            stylus_dispatcher: None,
            ape_create_hook: None,
            ape_selfdestruct_hook: None,
            stylus_trace_sink: None,
        }
    }
}

impl fmt::Debug for ArbitrumEvmExt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArbitrumEvmExt")
            .field("exec", &self.exec)
            .field("frame_caller_stack", &self.frame_caller_stack)
            .field("skip_beneficiary_reward", &self.skip_beneficiary_reward)
            .finish()
    }
}

impl ArbitrumEvmExt {
    pub fn reset_for_next_tx(&mut self) {
        self.exec.reset_for_next_tx();
        self.frame_caller_stack.clear();
    }
}

/// `evm2` type family for Arbitrum Nitro, ApeChain, and Arbitrum Classic.
#[derive(Clone, Copy, Debug)]
pub struct ArbitrumEvmTypes;

impl EvmTypesHost for ArbitrumEvmTypes {
    type ConfigSelector = ArbitrumConfigSelector;
    type SpecId = ArbitrumSpecId;
    type Tx = ArbitrumTxEnvelope;
    type EvmExt = ArbitrumEvmExt;
    type BlockEnvExt = ();
    type TxEnvExt = ArbitrumTxEnvExt;
    type MessageExt = ();
    type MessageResultExt = ();
    type TxResultExt = ArbitrumTxResultExt;
    type Host<'a> = Evm<'a, Self>;
}

/// Static opcode configuration parameterized by `(BASE_SPEC_ID, CUSTOM_SPEC_ID)`.
#[derive(Clone, Copy, Debug)]
pub struct ArbitrumConfig<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32>;

const fn build_arbitrum_opcode_config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32>(
) -> OpcodeConfig<ArbitrumEvmTypes> {
    let mut config = OpcodeConfig::base::<ArbitrumConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>>();
    match CUSTOM_SPEC_ID as u8 {
        CUSTOM_FAST_NITRO => {
            instructions::install_nitro_base_instructions(&mut config);
        }
        CUSTOM_METERED_NITRO => {
            instructions::install_nitro_base_instructions(&mut config);
            multigas::install_metered_instructions(&mut config);
        }
        CUSTOM_CLASSIC => {
            classic::install_classic_instructions(&mut config);
        }
        _ => panic!("invalid Arbitrum CUSTOM_SPEC_ID"),
    }
    config
}

impl<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> EvmConfig<ArbitrumEvmTypes>
    for ArbitrumConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>
{
    const BASE_SPEC_ID: SpecId =
        SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid Arbitrum base SpecId");
    const OPCODE_CONFIG: &'static OpcodeConfig<ArbitrumEvmTypes> =
        &build_arbitrum_opcode_config::<BASE_SPEC_ID, CUSTOM_SPEC_ID>();
}

/// Selector mapping [`ArbitrumSpecId`] to its monomorphized [`ExecutionConfig`].
#[derive(Clone, Copy, Debug)]
pub struct ArbitrumConfigSelector;

impl EvmConfigSelector<ArbitrumEvmTypes> for ArbitrumConfigSelector {
    type Config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> =
        ArbitrumConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>;

    fn execution_config(spec: ArbitrumSpecId) -> ExecutionConfig<ArbitrumEvmTypes> {
        let config = match spec.custom {
            CUSTOM_FAST_NITRO => evm2::spec_to_generic!(spec.base, |S| {
                ExecutionConfig::for_config::<ArbitrumConfig<S, { CUSTOM_FAST_NITRO as u32 }>>()
            }),
            CUSTOM_METERED_NITRO => evm2::spec_to_generic!(spec.base, |S| {
                ExecutionConfig::for_config::<ArbitrumConfig<S, { CUSTOM_METERED_NITRO as u32 }>>()
            }),
            CUSTOM_CLASSIC => ExecutionConfig::for_config::<
                ArbitrumConfig<{ SpecId::BERLIN as u32 }, { CUSTOM_CLASSIC as u32 }>,
            >(),
            _ => unreachable!("invalid ArbitrumSpecId::custom {}", spec.custom),
        };
        let mut version = *config.version();
        apply_arbitrum_spec_version_adjustments(spec, &mut version);
        config.with_version(version)
    }
}

#[inline]
pub fn apply_arbitrum_spec_version_adjustments(spec: ArbitrumSpecId, version: &mut Version) {
    if spec.is_classic() {
        version.features.remove(
            EvmFeatures::NONCE_CHECK
                | EvmFeatures::BALANCE_CHECK
                | EvmFeatures::EIP3607
                | EvmFeatures::BASE_FEE_CHECK
                | EvmFeatures::FEE_CHARGE
                | EvmFeatures::EIP7623,
        );
    } else {
        // Nitro delegates EIP-3541 + Stylus 0xef component exception to `nitro_return` (0xf3).
        version.features.remove(EvmFeatures::EIP3541);
    }
}

/// Populates (or returns) [`ArbitrumBaseStateSnapshot`] for read-only calls on `evm`.
pub fn ensure_read_only_base_snapshot(
    evm: &mut Evm<'_, ArbitrumEvmTypes>,
) -> DbResult<ArbitrumBaseStateSnapshot> {
    if let Some(snap) = evm.ext().base_state_snapshot {
        return Ok(snap);
    }
    let arbos_version = evm2_arbos::try_arbos_version(evm.state_mut())?;
    let eip7623_enabled =
        evm2_arbos::try_is_calldata_price_increase_enabled(evm.state_mut(), arbos_version)?;
    let net_fee_slot = arbos_state::slot_at(&[], arbos_state::NETWORK_FEE_ACCOUNT_OFFSET);
    let net_fee_word = evm
        .state_mut()
        .storage_slot_untracked(&arbos_state::ARBOS_STATE_ADDRESS, &net_fee_slot)?;
    let net_fee_bytes = net_fee_word.to_be_bytes::<32>();
    let network_fee_account = Address::from_slice(&net_fee_bytes[12..]);
    let pricing = ArbPricing::read_from_evm2_state(evm.state_mut())?;
    let snap = ArbitrumBaseStateSnapshot {
        arbos_version,
        eip7623_enabled,
        network_fee_account,
        pricing,
    };
    evm.ext_mut().base_state_snapshot = Some(snap);
    Ok(snap)
}

/// Builds an [`ExecutionConfig`] for `(spec, version)` with Arbitrum's feature adjustments.
pub fn arbitrum_execution_config(
    spec: ArbitrumSpecId,
    mut version: Version,
) -> ExecutionConfig<ArbitrumEvmTypes> {
    apply_arbitrum_spec_version_adjustments(spec, &mut version);
    ExecutionConfig::for_spec_and_version(spec, version)
}
