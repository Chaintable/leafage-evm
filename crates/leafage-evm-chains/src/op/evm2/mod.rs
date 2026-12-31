//! `evm2` execution engine support for OP Stack (`Bedrock` through `Lagoon`)
//! and OP Mainnet pre-Bedrock (`l2geth` OVM 2.0 Istanbul and Berlin).

pub mod handler;
pub mod l1block;
pub mod legacy;
pub mod precompile;
pub mod tx;

#[cfg(test)]
mod tests;

pub use self::handler::{new_op_evm, op_tx_registry};
pub use self::precompile::OpEvm2Precompiles;
pub use self::tx::{OpDepositTx, OpTxEnvelope};

use crate::op::{
    legacy::{op_legacy_spec_at, EIP3529_SSTORE_CLEARS_REFUND},
    mainnet::{OP_MAINNET_BEDROCK_BLOCK, OP_MAINNET_CHAIN_ID},
    schedule::op_stack_spec_at,
};
use alloy::primitives::U256;
use evm2::{
    registry::HandlerError, version::GasId, Evm, EvmConfig, EvmConfigSelector, EvmFeatures,
    EvmTypesHost, ExecutionConfig, OpcodeConfig, SpecId, TxResultExt, Version,
};
use leafage_evm_types::{evm2::RpcHalt, DebankErrorCode, OpSpecId, PreErrorCode};
use op_revm::L1BlockInfo;
use std::fmt;

/// Standard opcode table tier (`Op(_)` and `LegacyBerlin`).
pub const CUSTOM_STANDARD: u8 = 0;

/// Pre-Bedrock OP Mainnet Istanbul opcode table tier (`enableMinimal2929` + `OVM_DeployerWhitelist`).
pub const CUSTOM_LEGACY_ISTANBUL: u8 = 1;

/// Resolved `evm2` fork for `--evm-type=op`, covering both OP Mainnet pre-Bedrock
/// (`l2geth` OVM 2.0) and post-Bedrock OP Stack hardforks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpEvm2Spec {
    LegacyIstanbul,
    LegacyBerlin,
    Op(OpSpecId),
}

impl Default for OpEvm2Spec {
    fn default() -> Self {
        Self::Op(OpSpecId::default())
    }
}

impl OpEvm2Spec {
    /// Resolves the executing fork for `(chain_id, block_number, block_timestamp)` with
    /// `configured_spec` as fallback for OP-Stack chains without a built-in schedule.
    #[inline]
    pub fn resolve(
        chain_id: u64,
        block_number: u64,
        block_timestamp: u64,
        configured_spec: OpSpecId,
    ) -> Self {
        if chain_id == OP_MAINNET_CHAIN_ID && block_number < OP_MAINNET_BEDROCK_BLOCK {
            return match op_legacy_spec_at(block_number) {
                revm::primitives::hardfork::SpecId::ISTANBUL => Self::LegacyIstanbul,
                _ => Self::LegacyBerlin,
            };
        }
        let op_spec =
            op_stack_spec_at(chain_id, block_number, block_timestamp).unwrap_or(configured_spec);
        Self::Op(op_spec)
    }

    #[inline]
    pub const fn is_legacy(self) -> bool {
        matches!(self, Self::LegacyIstanbul | Self::LegacyBerlin)
    }

    #[inline]
    pub const fn op_spec(self) -> Option<OpSpecId> {
        match self {
            Self::Op(spec) => Some(spec),
            Self::LegacyIstanbul | Self::LegacyBerlin => None,
        }
    }

    #[inline]
    pub const fn custom_tier(self) -> u8 {
        match self {
            Self::LegacyIstanbul => CUSTOM_LEGACY_ISTANBUL,
            Self::LegacyBerlin | Self::Op(_) => CUSTOM_STANDARD,
        }
    }
}

#[inline]
pub const fn op_spec_to_evm2_spec(spec: OpSpecId) -> SpecId {
    match spec {
        OpSpecId::BEDROCK | OpSpecId::REGOLITH => SpecId::MERGE,
        OpSpecId::CANYON => SpecId::SHANGHAI,
        OpSpecId::ECOTONE | OpSpecId::FJORD | OpSpecId::GRANITE | OpSpecId::HOLOCENE => {
            SpecId::CANCUN
        }
        OpSpecId::ISTHMUS | OpSpecId::JOVIAN => SpecId::PRAGUE,
        OpSpecId::KARST | OpSpecId::LAGOON => SpecId::OSAKA,
    }
}

impl From<OpEvm2Spec> for SpecId {
    #[inline]
    fn from(spec: OpEvm2Spec) -> Self {
        match spec {
            OpEvm2Spec::LegacyIstanbul => SpecId::ISTANBUL,
            OpEvm2Spec::LegacyBerlin => SpecId::BERLIN,
            OpEvm2Spec::Op(op_spec) => op_spec_to_evm2_spec(op_spec),
        }
    }
}

/// OP transaction result extension formatting halts identically to `op_revm::OpHaltReason`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpTxResultExt {
    pub failed_deposit: bool,
    pub precompile_error_context: Option<String>,
}

impl RpcHalt for OpTxResultExt {
    fn debank_code(result: &TxResultExt<Self>) -> DebankErrorCode {
        if result.ext.failed_deposit {
            DebankErrorCode::EvmFailed
        } else {
            result.stop.into()
        }
    }

    fn pre_code(result: &TxResultExt<Self>) -> PreErrorCode {
        if result.ext.failed_deposit {
            PreErrorCode::UnKnown
        } else {
            result.stop.into()
        }
    }

    fn halt_text(result: &TxResultExt<Self>) -> String {
        if result.ext.failed_deposit {
            "FailedDeposit".to_string()
        } else if let Some(ctx) = &result.ext.precompile_error_context {
            format!("Base(PrecompileErrorWithContext({ctx:?}))")
        } else {
            format!("Base({})", leafage_evm_types::evm2::halt_text(result.stop))
        }
    }
}

/// OP-specific transaction validation errors carried in `HandlerError::External`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpInvalidTransaction {
    MissingEnvelopedTx,
    OverflowPaymentInTransaction,
}

impl fmt::Display for OpInvalidTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingEnvelopedTx => {
                f.write_str(&op_revm::OpTransactionError::MissingEnvelopedTx.to_string())
            }
            Self::OverflowPaymentInTransaction => f.write_str("overflow payment in transaction"),
        }
    }
}

impl std::error::Error for OpInvalidTransaction {}

impl From<OpInvalidTransaction> for HandlerError {
    #[inline]
    fn from(err: OpInvalidTransaction) -> Self {
        Self::external(err)
    }
}

/// Instance-level OP execution state stored on `evm2::Evm<OpEvmTypes>`.
#[derive(Clone, Debug, Default)]
pub struct OpEvmExt {
    /// Whether sender balance validation is enforced (`BALANCE_CHECK`), tracked
    /// independently of `FEE_CHARGE` so `0x7E` deposits enforce balance checks
    /// even when fee charging is disabled (`OpHandler` parity).
    pub enforce_balance_check: bool,
    /// Clean `L1BlockInfo` snapshot (`tx_l1_cost == None`) cached only across read-only
    /// calls sharing an immutable `overlay_db` at `(l2_block_number, op_spec)`.
    /// Cleared before every committing transaction so mid-simulation `L1_BLOCK_CONTRACT`
    /// storage updates are always observed.
    pub read_only_l1_block_info: Option<(U256, OpSpecId, L1BlockInfo)>,
    /// Per-transaction working `L1BlockInfo` populated during preparation and consumed during settlement.
    pub(crate) current_tx_l1_info: Option<L1BlockInfo>,
    /// Current transaction sender stored during `prevalidate_ethereum_tx`.
    pub(crate) current_tx_caller: alloy::primitives::Address,
    /// Top-level precompile halt message captured at `depth == initial_call_depth`.
    pub(crate) top_level_precompile_halt: Option<String>,
}

impl OpEvmExt {
    #[inline]
    pub fn reset_tx_scratch(&mut self) {
        self.current_tx_l1_info = None;
        self.current_tx_caller = alloy::primitives::Address::ZERO;
        self.top_level_precompile_halt = None;
    }
}

/// `evm2` type family for OP Stack and OP Mainnet pre-Bedrock.
#[derive(Clone, Copy, Debug)]
pub struct OpEvmTypes;

impl EvmTypesHost for OpEvmTypes {
    type ConfigSelector = OpConfigSelector;
    type SpecId = OpEvm2Spec;
    type Tx = OpTxEnvelope;
    type EvmExt = OpEvmExt;
    type BlockEnvExt = ();
    type TxEnvExt = ();
    type MessageExt = ();
    type MessageResultExt = ();
    type TxResultExt = OpTxResultExt;
    type Host<'a> = Evm<'a, Self>;
}

/// Static opcode configuration parameterized by `(BASE_SPEC_ID, CUSTOM_SPEC_ID)`.
#[derive(Clone, Copy, Debug)]
pub struct OpConfig<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32>;

const fn build_op_opcode_config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32>(
) -> OpcodeConfig<OpEvmTypes> {
    let mut config = OpcodeConfig::base::<OpConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>>();
    match CUSTOM_SPEC_ID as u8 {
        CUSTOM_STANDARD => {}
        CUSTOM_LEGACY_ISTANBUL => {
            legacy::install_legacy_istanbul_instructions(&mut config);
        }
        _ => panic!("invalid OP CUSTOM_SPEC_ID"),
    }
    config
}

impl<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> EvmConfig<OpEvmTypes>
    for OpConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>
{
    const BASE_SPEC_ID: SpecId =
        SpecId::try_from_u32(BASE_SPEC_ID).expect("invalid OP base SpecId");
    const OPCODE_CONFIG: &'static OpcodeConfig<OpEvmTypes> =
        &build_op_opcode_config::<BASE_SPEC_ID, CUSTOM_SPEC_ID>();
}

/// Selector mapping [`OpEvm2Spec`] to its monomorphized [`ExecutionConfig`].
#[derive(Clone, Copy, Debug)]
pub struct OpConfigSelector;

impl EvmConfigSelector<OpEvmTypes> for OpConfigSelector {
    type Config<const BASE_SPEC_ID: u32, const CUSTOM_SPEC_ID: u32> =
        OpConfig<BASE_SPEC_ID, CUSTOM_SPEC_ID>;

    fn execution_config(spec: OpEvm2Spec) -> ExecutionConfig<OpEvmTypes> {
        let base_spec = SpecId::from(spec);
        let config = match spec.custom_tier() {
            CUSTOM_STANDARD => evm2::spec_to_generic!(base_spec, |S| {
                ExecutionConfig::for_config::<OpConfig<S, { CUSTOM_STANDARD as u32 }>>()
            }),
            CUSTOM_LEGACY_ISTANBUL => ExecutionConfig::for_config::<
                OpConfig<{ SpecId::ISTANBUL as u32 }, { CUSTOM_LEGACY_ISTANBUL as u32 }>,
            >(),
            tier => unreachable!("invalid OpEvm2Spec custom tier {tier}"),
        };
        let mut version = *config.version();
        apply_op_spec_version_adjustments(spec, &mut version);
        config.with_version(version)
    }
}

/// Applies OP-specific and `l2geth` legacy version adjustments on top of an already-configured
/// [`Version`]. Must be called **after** `ChainCfg::apply` so runtime version construction
/// preserves these settings.
#[inline]
pub fn apply_op_spec_version_adjustments(spec: OpEvm2Spec, version: &mut Version) {
    // OP handler owns exact revm/op-revm caller fee and value-floor accounting;
    // disable evm2's stock max-fee top-up so `BALANCE(CALLER)` and post-commit
    // balances never gain `max_fee - effective_fee` surplus.
    version.features.remove(EvmFeatures::BALANCE_TOP_UP);

    if spec == OpEvm2Spec::LegacyBerlin {
        // l2geth Berlin enabled EIP-3529 refund amounts while keeping the Berlin half-gas cap.
        version.gas_params.set(
            GasId::SstoreClearingSlotRefund,
            EIP3529_SSTORE_CLEARS_REFUND as u32,
        );
        version.gas_params.set(GasId::SelfdestructRefund, 0);
    }
}

/// Builds an [`ExecutionConfig`] for `(spec, version)` with OP's version adjustments applied.
#[inline]
pub fn op_execution_config(spec: OpEvm2Spec, mut version: Version) -> ExecutionConfig<OpEvmTypes> {
    apply_op_spec_version_adjustments(spec, &mut version);
    ExecutionConfig::for_spec_and_version(spec, version)
}
