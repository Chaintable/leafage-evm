mod configurable;

use crate::tempo::api::{TempoEvmTypes, TempoInvalidTransaction};
use crate::tempo::hardfork::TempoHardfork;
use crate::tempo::tx::{ScopeCounts, TempoCall, TempoSigType, TempoTxEnv, TempoTxFields};
use alloy::consensus::Transaction;
use alloy::eips::eip2718::Typed2718;
use alloy::primitives::{Address, Bytes, TxKind, U256};
use evm2::{
    env::TxEnv,
    ethereum::{
        self,
        eip7702::{apply_auth_list, AuthRefunds, Eip7702Authorization},
    },
    handler::GasSettlement,
    interpreter::{GasTracker, InstrStop, MessageResult},
    registry::{handler, HandlerError, HandlerResult, TxRegistry, TxRequest},
    version::{GasId, GasParams},
    Evm, EvmFeatures, SpecId, TxResult,
};

type TempoEvm<'a> = Evm<'a, TempoEvmTypes>;

/// A failure without a dedicated error, printed as its reason.
fn custom(reason: impl Into<String>) -> HandlerError {
    HandlerError::Fatal(reason.into().into())
}

/// A transaction check failure without a dedicated error, printed as its reason.
/// Unlike [`custom`], it fails only its own call in a batch.
fn rejected(reason: impl Into<String>) -> HandlerError {
    TempoInvalidTransaction::Rejected(reason.into()).into()
}

// ---------------------------------------------------------------------------
// AA gas constants — ported from Tempo writer: crates/revm/src/handler.rs
// ---------------------------------------------------------------------------

/// Expiring nonce key sentinel value (U256::MAX).
const TEMPO_EXPIRING_NONCE_KEY: U256 = U256::MAX;

/// Gas cost for expiring nonce transactions (replay check + insert).
/// 2 cold SLOADs + 1 warm SLOAD + 3 SSTOREs at RESET price.
/// Total: 2*2100 + 100 + 3*2900 = 13,000 gas.
///
/// See TIP-1009: <https://docs.tempo.xyz/protocol/tips/tip-1009>
const EXPIRING_NONCE_GAS: u64 = 2 * 2_100 + 100 + 3 * 2_900; // 13_000

/// Additional gas for P256 signature verification.
/// P256 precompile (6900, EIP-7951) + 1100 for 129 extra bytes - ecrecover savings (3000).
const P256_VERIFY_GAS: u64 = 5_000;

/// Additional gas for Keychain signatures: COLD_SLOAD_COST (2100) + 900 processing.
const KEYCHAIN_VALIDATION_GAS: u64 = 2_100 + 900; // 3_000

/// ECRECOVER gas cost (baseline for key authorization signature).
const ECRECOVER_GAS: u64 = 3_000;

/// Base gas for KeyAuthorization pre-T1B (22k storage + 5k buffer).
const KEY_AUTH_BASE_GAS: u64 = 27_000;

/// Gas per spending limit in KeyAuthorization pre-T1B.
const KEY_AUTH_PER_LIMIT_GAS: u64 = 22_000;

/// T5 witness authorization emits one additional LOG3 event.
const KEY_AUTH_EXTRA_EVENT_BUFFER: u64 = 1_500;

/// TIP-1000 auth account creation cost (EIP-7702 auth with nonce==0): the T1
/// new-account cost, nothing before T1.
fn tip1000_auth_account_creation_gas(gas_params: &GasParams, hardfork: TempoHardfork) -> u64 {
    if hardfork.is_t1() {
        gas_params.get(GasId::NewAccountCost)
    } else {
        0
    }
}

/// Intrinsic and calldata floor gas of a transaction.
#[derive(Clone, Copy, Debug, Default)]
struct InitialAndFloorGas {
    initial_regular_gas: u64,
    floor_gas: u64,
}

// ---------------------------------------------------------------------------
// EIP-7702 delegation helper for AA auth list
// ---------------------------------------------------------------------------

/// Lightweight EIP-7702 delegation entry for `apply_auth_list`.
///
/// The authority is provided directly (no signature recovery). Used for AA
/// transactions where the RPC caller provides authority + delegate addresses
/// explicitly.
struct TempoAuthDelegation {
    authority: Address,
    delegate: Address,
    chain_id: U256,
    nonce: u64,
}

impl Eip7702Authorization for &TempoAuthDelegation {
    fn authority(&self) -> Option<Address> {
        Some(self.authority)
    }
    fn chain_id(&self) -> U256 {
        self.chain_id
    }
    fn nonce(&self) -> u64 {
        self.nonce
    }
    fn address(&self) -> Address {
        self.delegate
    }
}

/// Returns the Tempo transaction registry for `spec`. Every transaction type
/// runs through [`TempoHandler`] with the whole environment.
pub fn tempo_tx_registry(
    spec: TempoHardfork,
) -> TxRegistry<TempoEvmTypes, TxResult<TempoEvmTypes>> {
    fn whole(tx: &TempoTxEnv) -> Option<&TempoTxEnv> {
        Some(tx)
    }
    let spec_id = SpecId::from(spec);
    let mut registry = TxRegistry::new().with_handler(
        0,
        whole,
        handler(TempoHandler::prepare, TempoHandler::execute),
    );
    if spec_id.enables(SpecId::BERLIN) {
        registry.register(1, whole, handler(TempoHandler::prepare, TempoHandler::execute));
    }
    if spec_id.enables(SpecId::LONDON) {
        registry.register(2, whole, handler(TempoHandler::prepare, TempoHandler::execute));
    }
    if spec_id.enables(SpecId::PRAGUE) {
        registry.register(4, whole, handler(TempoHandler::prepare, TempoHandler::execute));
    }
    registry.register(
        crate::tempo::tx::TEMPO_TX_TYPE_ID,
        whole,
        handler(TempoHandler::prepare, TempoHandler::execute),
    );
    registry
}

/// Tempo handler: the standard Ethereum flow with Tempo validation, and batch
/// execution for type 0x76 transactions with `aa_calls`.
pub struct TempoHandler;

/// Validation results the execution of a transaction uses.
pub struct Prepared {
    init_gas: InitialAndFloorGas,
    eip7702_refund: u64,
}

impl TempoHandler {
    /// Validation and pre-execution, in revm's handler order.
    fn prepare(req: &mut TxRequest<'_, '_, TempoEvmTypes, TempoTxEnv>) -> HandlerResult<Prepared> {
        let tx = req.envelope;
        let evm = &mut *req.host;
        Self::validate_env(evm, tx)?;
        let mut init_gas = Self::validate_initial_tx_gas(evm, tx)?;
        Self::validate_against_state_and_deduct_caller(evm, tx)?;
        let eip7702_refund = Self::pre_execution_with_initial_gas(evm, tx, Some(&mut init_gas))?;
        Ok(Prepared {
            init_gas,
            eip7702_refund,
        })
    }

    fn execute(
        req: TxRequest<'_, '_, TempoEvmTypes, TempoTxEnv>,
        prepared: Prepared,
    ) -> HandlerResult<TxResult<TempoEvmTypes>> {
        Self::run_after_validation(req.host, req.envelope, prepared)
    }

    /// Pre-execution with Tempo's inline key authorization, which may raise
    /// `init_gas` after validation. Caller validation already ran.
    /// Returns the EIP-7702 refund.
    fn pre_execution_with_initial_gas(
        evm: &mut TempoEvm<'_>,
        tx: &TempoTxEnv,
        init_gas: Option<&mut InitialAndFloorGas>,
    ) -> HandlerResult<u64> {
        Self::load_accounts(evm, tx);
        // EIP-2780 stays disabled, so applying the authorization list charges no gas.
        let t14_aa = evm.config_spec_id().is_t14() && tx.tempo_fields.is_some();
        let mut eip7702_refund = if t14_aa {
            0
        } else {
            Self::apply_eip7702_auth_list(evm, tx)?
        };

        validate_existing_keychain_transaction(evm, tx)?;

        // Resolve the writer-equivalent fee token once and warm its payer balance.
        // The cached result also keeps TIP-1060 accounting stable across AA calls.
        warm_fee_token_balance(evm, tx)?;

        check_and_mark_expiring_nonce_if_needed(evm, tx)?;
        increment_2d_nonce_if_needed(evm, tx)?;
        set_keychain_tx_origin(evm, tx);
        set_channel_open_context_hash(evm, tx);

        let transaction_key = tx.tempo_fields.as_ref().and_then(|fields| fields.key_id);
        let same_tx_key_authorization_use = tx
            .tempo_fields
            .as_ref()
            .and_then(|fields| {
                Some(
                    fields.key_id?
                        == fields
                            .key_auth
                            .as_ref()?
                            .signed_authorization
                            .as_ref()?
                            .authorization
                            .key_id,
                )
            })
            .unwrap_or(false);

        apply_signed_key_authorization(evm, tx, init_gas)?;

        if t14_aa {
            eip7702_refund = Self::apply_eip7702_auth_list(evm, tx)?;
        }
        evm.ext_mut().registration_logs.clear();
        if evm.config_spec_id().is_t14() {
            let start = evm.logs().len();
            configurable::register_and_seed_authority(evm, tx)?;
            evm.ext_mut().registration_logs = evm.logs()[start..].to_vec();
        }

        if let Some(key_id) = transaction_key.filter(|_| same_tx_key_authorization_use) {
            set_keychain_transaction_key(evm, key_id);
        }

        Ok(eip7702_refund)
    }

    /// Warms the accounts every transaction starts with (revm `load_accounts`).
    fn load_accounts(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) {
        // An AA transaction warms its caller and first call target instead
        // (writer: handler.rs `warm_aa_accounts`).
        let to = match tx.tempo_fields.as_ref().and_then(|f| f.aa_calls.first()) {
            Some(call) => {
                evm.state_mut().prewarm(&tx.caller);
                call.to
            }
            None => tx.kind(),
        };
        ethereum::warm_base_accounts(evm, to);
        ethereum::warm_access_list(evm, tx.access_list_or_empty());
    }

    /// Runs the tail of the transaction after validation.
    fn run_after_validation(
        evm: &mut TempoEvm<'_>,
        tx: &TempoTxEnv,
        prepared: Prepared,
    ) -> HandlerResult<TxResult<TempoEvmTypes>> {
        let Prepared {
            init_gas,
            eip7702_refund,
        } = prepared;
        let basefee = evm.block().basefee.saturating_to::<u64>();
        let gas_price = U256::from(tx.effective_gas_price(Some(basefee)));
        let chain_id = U256::from(evm.version().chain_id);
        *evm.tx_env_mut() = TxEnv::<TempoEvmTypes> {
            origin: tx.caller,
            gas_price,
            chain_id,
            ..TxEnv::<TempoEvmTypes>::default()
        };
        let exec_result =
            if let Some(oog) = oog_frame_result_if_intrinsic_exceeds_limit(tx, &init_gas) {
                // Execution is skipped; the pre-execution changes stay applied.
                oog
            } else {
                let gas = GasTracker::new(tx.gas_limit() - init_gas.initial_regular_gas);
                Self::execution(evm, tx, gas)?
            };
        Self::post_execution(evm, tx, gas_price, exec_result, init_gas, eip7702_refund)
    }

    /// Validates the transaction environment for Tempo.
    ///
    /// Ported from Tempo writer: crates/revm/src/handler.rs `validate_env`.
    /// Key Tempo-specific checks:
    /// 1. Value transfer rejection (Tempo has no native token, all balances are 0)
    /// 2. AA calls structure validation (non-empty, CREATE rules)
    fn validate_env(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) -> HandlerResult<()> {
        // Tempo: value transfer is not allowed (all accounts have zero native balance).
        // Ported from writer: handler.rs:1243. An AA transaction checks the value of
        // each call instead (`calculate_aa_batch_intrinsic_gas`; writer: handler.rs:1447).
        if !tx.is_aa() && !tx.value().is_zero() {
            return Err(rejected("value transfer not allowed on Tempo"));
        }

        // Standard validation (chain_id, gas limits, tx type, etc.).
        // The protocol nonce cannot be u64::MAX because it is incremented after
        // execution. Expiring nonces are never incremented, so validate the rest with a
        // temporary in-range value. Before T12 the pre-execution expiring nonce check
        // still rejects the discriminator with ExpiringNonceNonceNotZero
        // (writer: handler.rs `validate_env`).
        let is_max_expiring_nonce = evm.config_spec_id().is_t1()
            && tx.nonce() == u64::MAX
            && tx
                .tempo_fields
                .as_ref()
                .is_some_and(|fields| fields.nonce_key == TEMPO_EXPIRING_NONCE_KEY);
        validate_tx_env(evm, tx, if is_max_expiring_nonce { 0 } else { tx.nonce() })?;

        // AA-specific validations.
        if let Some(fields) = tx.tempo_fields.as_ref() {
            let calls = &fields.aa_calls;

            // Validate calls structure (ported from writer: validate_calls).
            if calls.is_empty() {
                return Err(rejected("AA calls list cannot be empty"));
            }
            let has_auth_list = !fields.auth_list.is_empty();
            let mut iter = calls.iter();
            if let Some(first) = iter.next() {
                if has_auth_list && first.to.is_create() {
                    return Err(rejected(
                        "calls cannot contain CREATE when authorization list is non-empty",
                    ));
                }
            }
            for call in iter {
                if call.to.is_create() {
                    return Err(rejected("only the first call in a batch can be CREATE"));
                }
            }

            // T3+: access-key transactions cannot start with CREATE
            // (ported from writer: handler.rs:1807-1818).
            if evm.config_spec_id().is_t3()
                && fields.is_keychain
                && calls.first().is_some_and(|call| call.to.is_create())
            {
                return Err(TempoInvalidTransaction::CallsValidation(
                    "access-key transactions cannot use CREATE as the first call",
                )
                .into());
            }

            for authorization in fields
                .auth_list
                .iter()
                .filter_map(|auth| auth.signed_authorization.as_ref())
            {
                authorization
                    .signature
                    .validate_version(evm.config_spec_id().is_t1c())
                    .map_err(custom)?;
            }
            // RPC requests cannot be subblock transactions (writer: handler.rs `prepare_aa`).
            if tempo_primitives::subblock::has_sub_block_nonce_key_prefix(&fields.nonce_key) {
                return Err(TempoInvalidTransaction::SubblockTransactionsDisabled.into());
            }

            validate_signed_key_authorization(evm, tx)?;

            // Validate time window (ported from writer: handler.rs:1755-1782).
            let block_ts: u64 = evm.block().timestamp.saturating_to();
            validate_time_window(fields.valid_after, fields.valid_before, block_ts)?;

            // Expiring nonce (nonceKey=MAX) requires validBefore to be set.
            // Ported from writer: handler.rs validate_env expiring nonce check.
            if evm.config_spec_id().is_t1()
                && fields.nonce_key == U256::MAX
                && fields.valid_before.is_none()
            {
                return Err(TempoInvalidTransaction::ExpiringNonceMissingValidBefore.into());
            }
        }

        Ok(())
    }

    /// Calculates initial gas costs with custom handling for AA transactions.
    ///
    /// Dispatches between standard and AA paths:
    /// - Standard tx: Ethereum intrinsic gas + TIP-1000 nonce==0 surcharge
    /// - AA tx (0x76 with aa_calls): custom batch gas calculation
    ///
    /// Ported from Tempo writer: crates/revm/src/handler.rs
    fn validate_initial_tx_gas(
        evm: &mut TempoEvm<'_>,
        tx: &TempoTxEnv,
    ) -> HandlerResult<InitialAndFloorGas> {
        let is_aa = tx
            .tempo_fields
            .as_ref()
            .is_some_and(|f| !f.aa_calls.is_empty());

        let gas_limit = tx.gas_limit();
        let mut init_gas = if is_aa {
            // AA transaction — use batch gas calculation.
            validate_aa_initial_tx_gas(evm, tx)?
        } else {
            // Standard transaction — use the version's gas parameters, which
            // carry the TIP-1000 overrides like tx_create_cost=500k.
            // Ported from writer: handler.rs:1337
            let (acc, storage) = ethereum::access_list_counts(tx.access_list_or_empty());
            let version = evm.version();

            // EIP-2780 is an Amsterdam feature and stays disabled on Tempo.
            let (initial_regular_gas, floor_gas) = ethereum::intrinsic_and_floor_gas(
                version,
                tx.caller,
                tx.kind(),
                tx.input(),
                acc,
                storage,
                tx.value(),
            );
            let mut init_gas = InitialAndFloorGas {
                initial_regular_gas: initial_regular_gas
                    + ethereum::eip7702::eip7702_authorization_gas(
                        version,
                        tx.authorizations().len(),
                    ),
                floor_gas,
            };

            // TIP-1000: EIP-7702 authorization_list entries with nonce==0
            // require additional auth_account_creation cost (250k gas).
            let hardfork = evm.config_spec_id();
            let gas_params = evm.version().gas_params;
            for auth in tx.authorizations() {
                if auth.nonce() == 0 {
                    init_gas.initial_regular_gas +=
                        tip1000_auth_account_creation_gas(&gas_params, hardfork);
                }
            }

            // TIP-1000: nonce == 0 requires additional new_account_cost (250k gas).
            if hardfork.is_t1() && tx.nonce() == 0 {
                init_gas.initial_regular_gas += gas_params.get(GasId::NewAccountCost);
            }

            // Re-validate gas_limit after adding surcharges.
            ethereum::validate_intrinsic_gas(gas_limit, init_gas.initial_regular_gas, 0)?;

            init_gas
        };

        // EIP-7623 floor for plain and AA transactions
        // (ported from writer: handler.rs:2134-2145).
        if !evm.feature(EvmFeatures::EIP7623) {
            init_gas.floor_gas = 0;
        }
        ethereum::validate_floor_gas(gas_limit, init_gas.floor_gas)?;

        Ok(init_gas)
    }

    /// Tempo keeps the account protocol nonce unchanged for CALL transactions
    /// that use a non-zero 2D nonce key. CREATE increments it when its frame
    /// is created.
    ///
    /// Writer never touches native balance: fees are paid in TIP-20 through the
    /// fee manager, which RPC simulations do not charge (reth sets
    /// `disable_fee_charge`). Ported from writer: handler.rs:1034-1043, :1222-1229.
    fn validate_against_state_and_deduct_caller(
        evm: &mut TempoEvm<'_>,
        tx: &TempoTxEnv,
    ) -> HandlerResult<()> {
        let uses_2d_nonce = tx
            .tempo_fields
            .as_ref()
            .is_some_and(|fields| !fields.nonce_key.is_zero());

        let registered_sender = if evm.config_spec_id().is_t14() {
            !configurable::commitment(evm, tx.caller)?.is_zero()
        } else {
            false
        };
        let eip3607 = evm.feature(EvmFeatures::EIP3607);
        // 2D and expiring nonces skip the protocol nonce check for this transaction
        // only; the EVM config is left untouched (writer: handler.rs:1032-1038).
        let nonce_check = evm.feature(EvmFeatures::NONCE_CHECK) && !uses_2d_nonce;
        let mut caller = evm.state_mut().account(&tx.caller)?;
        if eip3607
            && !caller.is_empty_code_hash()
            && !(registered_sender
                && caller.code_hash() == alloy::primitives::keccak256([0xef]))
        {
            let code = caller.load_code()?;
            if !code.is_empty() && !code.is_eip7702() {
                return Err(HandlerError::RejectCallerWithCode);
            }
        }
        if nonce_check && caller.nonce() != tx.nonce() {
            return Err(HandlerError::InvalidNonce {
                expected: caller.nonce(),
                got: tx.nonce(),
            });
        }
        caller.warm();
        caller.touch();
        // An AA transaction decides by its first call, not the envelope
        // (writer: handler.rs:1166 `apply_nonce`).
        let first_kind = tx
            .tempo_fields
            .as_ref()
            .and_then(|fields| fields.aa_calls.first())
            .map_or(tx.kind(), |call| call.to);
        if !uses_2d_nonce && first_kind.is_call() {
            caller.bump_nonce();
        }
        Ok(())
    }

    /// Applies the EIP-7702 delegations of the transaction and returns their refund.
    ///
    /// Like the writer, AA transactions (0x76) only apply `tempo_authorization_list`,
    /// even when it is empty. Each entry with `authority` + `delegate` fields sets
    /// the authority's code to `0xef0100 || delegate`.
    ///
    /// Entries without delegation fields (gas-only) are skipped.
    /// T1+: no refund (matching writer behavior).
    fn apply_eip7702_auth_list(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) -> HandlerResult<u64> {
        let chain_id = evm.version().chain_id;
        let mut refunds = AuthRefunds::new(evm.version());
        let Some(fields) = &tx.tempo_fields else {
            if let Some(eip7702) = tx.base.as_eip7702() {
                apply_auth_list(evm, chain_id, eip7702.authorizations(), &mut refunds)?;
            }
            return Ok(refunds.execution_refund);
        };

        // Build delegation entries from auth_list items that have authority + delegate.
        let hardfork = evm.config_spec_id();
        let delegations: Vec<TempoAuthDelegation> = fields
            .auth_list
            .iter()
            .filter_map(|auth| {
                // Tempo rejects keychain delegations from T0, but still charges
                // their signature and authorization gas.
                if hardfork.is_t0() && auth.is_keychain {
                    return None;
                }
                let authority = auth.authority?;
                let delegate = auth.delegate?;
                let chain_id = auth.chain_id.unwrap_or(U256::from(chain_id));
                Some(TempoAuthDelegation {
                    authority,
                    delegate,
                    chain_id,
                    nonce: auth.nonce,
                })
            })
            .collect();

        apply_auth_list(evm, chain_id, delegations.iter(), &mut refunds)?;

        // TIP-1000: no refund on T1+ (matching writer handler.rs:660).
        if hardfork.is_t1() {
            return Ok(0);
        }
        Ok(refunds.execution_refund)
    }

    /// Dispatches to the batch path when `aa_calls` is present.
    fn execution(
        evm: &mut TempoEvm<'_>,
        tx: &TempoTxEnv,
        gas: GasTracker,
    ) -> HandlerResult<MessageResult<TempoEvmTypes>> {
        let calls = tx
            .tempo_fields
            .as_ref()
            .filter(|f| !f.aa_calls.is_empty())
            .map(|f| f.aa_calls.as_slice());

        if let Some(calls) = calls {
            // The calls run one level below the transaction, as in the writer, so
            // tracers nest them under one root (writer: handler.rs `execute_aa`).
            let initial_call_depth = evm.initial_call_depth();
            evm.set_initial_call_depth(initial_call_depth + 1);
            let result = execute_multi_call(evm, tx, gas, calls);
            evm.set_initial_call_depth(initial_call_depth);
            result
        } else {
            execute_single_call(evm, tx.caller, tx.kind(), tx.input(), tx.value(), gas)
        }
    }

    /// Settles the gas of an executed transaction. Fees are never charged or
    /// refunded: writer refunds through the fee manager (`collectFeePostTx`),
    /// skipped in RPC simulations because no fee was collected.
    fn post_execution(
        evm: &mut TempoEvm<'_>,
        tx: &TempoTxEnv,
        gas_price: U256,
        mut exec_result: MessageResult<TempoEvmTypes>,
        init_and_floor_gas: InitialAndFloorGas,
        eip7702_gas_refund: u64,
    ) -> HandlerResult<TxResult<TempoEvmTypes>> {
        let hardfork = evm.config_spec_id();
        if hardfork.is_t7() && exec_result.is_success() {
            super::storage_credits::apply_refund(evm, &mut exec_result)?;
        }

        exec_result
            .gas
            .record_refund(i64::try_from(eip7702_gas_refund).unwrap_or(i64::MAX));
        // A net-negative refund counter refunds the full cap (writer: `settle_transaction`).
        if exec_result.gas.refunded() < 0 {
            exec_result.gas.set_refunded(i64::MAX);
        }

        ethereum::finalize_gas(
            evm,
            GasSettlement {
                caller: tx.caller,
                gas_price,
                gas_limit: tx.gas_limit(),
                floor_gas: init_and_floor_gas.floor_gas,
                initial_state_gas: 0,
                result: exec_result,
            },
        )
    }
}

/// revm's `validate_tx_env` checks on the envelope; `nonce` replaces the
/// transaction nonce for the overflow check. An AA transaction's fees are
/// checked as the writer's `prepare_aa` does.
fn validate_tx_env(evm: &TempoEvm<'_>, tx: &TempoTxEnv, nonce: u64) -> HandlerResult<()> {
    let version = evm.version();
    let ty = tx.ty();
    let is_custom = tx.is_aa();
    ethereum::validate_chain_id(version, tx.chain_id(), ty == 0 || is_custom)?;
    ethereum::validate_tx_gas_limit_cap(version, tx.gas_limit())?;
    let basefee = evm.block().basefee;
    if is_custom {
        let max_fee = U256::from(tx.max_fee_per_gas());
        let priority_fee = U256::from(tx.max_priority_fee_per_gas().unwrap_or_default());
        ethereum::validate_priority_fee(version, max_fee, priority_fee)?;
        let gas_price = ethereum::effective_gas_price(max_fee, priority_fee, basefee);
        ethereum::validate_gas_price(version, gas_price, basefee)?;
    } else {
        match ty {
            0 | 1 => ethereum::validate_gas_price(
                version,
                U256::from(tx.max_fee_per_gas()),
                basefee,
            )?,
            _ => {
                let max_fee = U256::from(tx.max_fee_per_gas());
                ethereum::validate_priority_fee(
                    version,
                    max_fee,
                    U256::from(tx.max_priority_fee_per_gas().unwrap_or_default()),
                )?;
                ethereum::validate_gas_price(version, max_fee, basefee)?;
                if ty == 4 && tx.authorizations().is_empty() {
                    return Err(HandlerError::EmptyAuthorizationList);
                }
            }
        }
    }
    ethereum::validate_block_gas_limit(version, tx.gas_limit(), evm.block().gas_limit)?;
    // An AA transaction checks the initcode of each CREATE call instead
    // (`validate_aa_initial_tx_gas`; writer: handler.rs:1481).
    if !is_custom {
        ethereum::validate_create_initcode(version, tx.kind(), tx.input())?;
    }
    ethereum::validate_nonce_not_overflow(nonce)
}

// ---------------------------------------------------------------------------
// AA gas validation — ported from Tempo writer: crates/revm/src/handler.rs
// ---------------------------------------------------------------------------

/// Validates the time window for AA transactions.
///
/// Ported from Tempo writer: handler.rs:1755-1782 `validate_time_window`.
/// - `valid_after`: block_timestamp must be >= valid_after
/// - `valid_before`: block_timestamp must be < valid_before
#[inline]
fn validate_time_window(
    valid_after: Option<u64>,
    valid_before: Option<u64>,
    block_timestamp: u64,
) -> HandlerResult<()> {
    if let Some(after) = valid_after {
        if block_timestamp < after {
            return Err(rejected(format!(
                "transaction not yet valid: block_timestamp ({}) < valid_after ({})",
                block_timestamp, after
            )));
        }
    }
    if let Some(before) = valid_before {
        if block_timestamp >= before {
            return Err(rejected(format!(
                "transaction expired: block_timestamp ({}) >= valid_before ({})",
                block_timestamp, before
            )));
        }
    }
    Ok(())
}


/// Resolves the transaction fee token and warms the payer's balance slot.
///
/// Mirrors writer's `get_fee_token` followed by the balance read in
/// `validate_against_state_and_deduct_caller`. Resolution includes the explicit
/// override, same-transaction `setUserToken`, stored preference, TIP-20 call
/// inference, single-call DEX inference, and the fallback (pathUSD, then OUSD
/// from T13 when pathUSD cannot cover the maximum fee).
///
/// The selected token is cached on the EVM before calls execute. This is
/// required for AA batches: a prior call may update FeeManager storage, but the
/// writer continues using the token resolved from the transaction pre-state.
///
/// Returns an error if resolution or the balance read fails, matching writer's
/// pre-execution behavior instead of executing with an incorrect fallback.
fn warm_fee_token_balance(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) -> HandlerResult<()> {
    use crate::tempo::{
        fee_token::{
            FeeTokenCandidates, max_fee_in_token_units, resolve_fallback_from_storage,
            resolve_selected_from_storage,
        },
        precompile::{
            Handler, LeafageStorageProvider, StorageCtx, TempoPrecompileError,
            tip20::{TIP20Token, is_tip20_prefix},
        },
    };

    evm.ext_mut().resolved_fee_token = None;

    let caller = tx.caller;
    let fee_payer = tx
        .tempo_fields
        .as_ref()
        .and_then(|fields| fields.fee_payer)
        .unwrap_or(caller);
    let hardfork = evm.config_spec_id();
    let candidates = FeeTokenCandidates::from_tx(tx, fee_payer, hardfork);
    // Tempo uses a 256-bit gas payment calculation, without blob fees. Keep the
    // checked addition: a zero gas price does not imply a free nonzero-value call.
    let max_spending = U256::from(tx.gas_limit())
        .checked_mul(U256::from(tx.max_fee_per_gas()))
        .and_then(|fee| fee.checked_add(tx.value()));
    let max_fee = max_fee_in_token_units(tx.gas_limit(), tx.max_fee_per_gas());
    let map_error = |error: TempoPrecompileError| match error {
        TempoPrecompileError::Fatal(reason) => custom(reason),
        error => rejected(error.to_string()),
    };
    let selected = {
        let mut storage = LeafageStorageProvider::new_max_gas(evm, hardfork);
        StorageCtx::enter(&mut storage, || {
            resolve_selected_from_storage(candidates, fee_payer)
        })
        .map_err(map_error)?
    };
    let mut storage = LeafageStorageProvider::new_max_gas(evm, hardfork);
    let fee_token = match selected {
        Some(token) => token,
        None => StorageCtx::enter(&mut storage, || {
            resolve_fallback_from_storage(fee_payer, hardfork, max_fee)
        })
        .map_err(map_error)?
        .map_err(|insufficient| HandlerError::InsufficientFunds {
            fee: insufficient.required,
            balance: insufficient.available,
        })?,
    };
    // Writer validates the prefix even for free simulation, before reading
    // the balance. Do not require currency or deployed state for a free call.
    if !is_tip20_prefix(fee_token) {
        return Err(TempoInvalidTransaction::FeeTokenNotTip20 { address: fee_token }.into());
    }
    let max_spending = max_spending.ok_or_else(|| rejected("overflow payment in transaction"))?;
    if !max_spending.is_zero() {
        // Mirror ensure_tip20_usd: both len and the short-string read matter for
        // access ordering. Long metadata is rejected without loading its tail.
        let currency = StorageCtx::enter(&mut storage, || {
            let token = TIP20Token::from_address_unchecked(fee_token);
            let len = token.currency.len()?;
            if len > 31 {
                Ok(format!("<{len} bytes>"))
            } else {
                token.currency.read()
            }
        })
        .map_err(map_error)?;
        if currency != "USD" {
            return Err(TempoInvalidTransaction::FeeTokenNotUsdCurrency {
                address: fee_token,
                currency,
            }
            .into());
        }
    }
    StorageCtx::enter(&mut storage, || {
        TIP20Token::from_address_unchecked(fee_token).balances[fee_payer].read()
    })
    .map_err(map_error)?;
    drop(storage);
    evm.ext_mut().resolved_fee_token = Some(fee_token);

    Ok(())
}

/// Validates and records an AA transaction that uses the expiring nonce key.
///
/// Writer performs this state transition in `validate_against_state_and_deduct_caller`.
/// It must run before call execution so the replay marker persists even if the AA batch reverts.
fn check_and_mark_expiring_nonce_if_needed(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
) -> HandlerResult<()> {
    use crate::tempo::precompile::nonce::{INonce, NonceManager};
    use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx, TempoPrecompileError};
    use alloy::sol_types::SolError;

    let Some(fields) = tx.tempo_fields.as_ref() else {
        return Ok(());
    };
    let hardfork = evm.config_spec_id();
    if !hardfork.is_t1() || fields.nonce_key != TEMPO_EXPIRING_NONCE_KEY {
        return Ok(());
    }

    // TIP-1106: from T12 the nonce is an opaque discriminator committed to by the
    // signing and replay-protection hashes; before T12 it must be zero.
    if !hardfork.is_t12() && tx.nonce() != 0 {
        return Err(TempoInvalidTransaction::ExpiringNonceNonceNotZero.into());
    }

    let valid_before = fields
        .valid_before
        .ok_or(TempoInvalidTransaction::ExpiringNonceMissingValidBefore)?;
    // This override applies to pre-T1B too: unsigned RPC tx_hash is zero.
    // It must not replace the identity used to seed the MPP open context.
    let replay_hash = if let Some(id) = tx.stateful_simulation_replay_id {
        id
    } else if hardfork.is_t1b() {
        tx.unique_tx_identifier.ok_or_else(|| {
            custom("expiring nonce transaction requires a transaction identifier")
        })?
    } else {
        tx.tx_hash
    };
    let timestamp = evm.block().timestamp.saturating_to::<u64>();
    let max_expiry_secs = hardfork.expiring_nonce_max_expiry_secs();

    let mut storage = LeafageStorageProvider::new_max_gas(evm, hardfork);
    StorageCtx::enter(&mut storage, || {
        // Writer excludes nonce-manager bookkeeping from TIP-1060 storage credits.
        StorageCtx.set_tip1060_storage_credits(false);
        NonceManager::new().check_and_mark_expiring_nonce(replay_hash, valid_before)
    })
    .map_err(|error| {
        if let TempoPrecompileError::Fatal(reason) = &error {
            return custom(reason.clone());
        }

        let selector = error.selector();
        let reason = if selector == INonce::InvalidExpiringNonceExpiry::SELECTOR {
            let max_allowed = timestamp.saturating_add(max_expiry_secs);
            if valid_before <= timestamp {
                format!(
                    "expiring nonce transaction expired: valid_before ({valid_before}) <= block timestamp ({timestamp})"
                )
            } else {
                format!(
                    "expiring nonce valid_before ({valid_before}) too far in the future: must be within {max_expiry_secs}s of block timestamp ({timestamp}), max allowed is {max_allowed}"
                )
            }
        } else if selector == INonce::ExpiringNonceReplay::SELECTOR {
            "Tempo Transaction nonce error: ExpiringNonceReplay(ExpiringNonceReplay)".into()
        } else if selector == INonce::ExpiringNonceSetFull::SELECTOR {
            "Tempo Transaction nonce error: ExpiringNonceSetFull(ExpiringNonceSetFull)".into()
        } else {
            error.to_string()
        };
        TempoInvalidTransaction::NonceManagerError(reason).into()
    })
}

/// Increments the 2D nonce in NonceManager for AA txs with nonceKey > 0.
///
/// Uses the NonceManager implementation so overflow, storage errors, and the
/// `NonceIncremented` event match writer behavior.
#[inline]
fn increment_2d_nonce_if_needed(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) -> HandlerResult<()> {
    use crate::tempo::precompile::nonce::{INonce, NonceManager};
    use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx, TempoPrecompileError};
    use alloy::sol_types::SolError;

    let hardfork = evm.config_spec_id();
    let nonce_key = tx
        .tempo_fields
        .as_ref()
        .map(|f| f.nonce_key)
        .unwrap_or_default();

    // MAX becomes the expiring nonce sentinel at T1. Before T1 it is a regular
    // 2D nonce key and must increment the NonceManager mapping.
    if nonce_key.is_zero() || (hardfork.is_t1() && nonce_key == U256::MAX) {
        return Ok(());
    }

    let caller = tx.caller;
    let mut storage = LeafageStorageProvider::new_max_gas(evm, hardfork);
    StorageCtx::enter(&mut storage, || {
        StorageCtx.set_tip1060_storage_credits(false);
        NonceManager::new().increment_nonce(caller, nonce_key)
    })
    .map(|_| ())
    .map_err(|error| match error {
        TempoPrecompileError::Fatal(reason) => custom(reason),
        error => {
            let reason = if error.selector() == INonce::NonceOverflow::SELECTOR {
                "Tempo Transaction nonce error: NonceOverflow(NonceOverflow)".into()
            } else {
                error.to_string()
            };
            TempoInvalidTransaction::NonceManagerError(reason).into()
        }
    })
}

fn set_keychain_tx_origin(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) {
    use crate::tempo::precompile::{account_keychain::transient_slots, ACCOUNT_KEYCHAIN_ADDRESS};

    let (_, tx_origin_slot) = transient_slots(evm.config_spec_id());
    evm.state_mut().tstore(
        &ACCOUNT_KEYCHAIN_ADDRESS,
        &U256::from(tx_origin_slot),
        &tx.caller.into_word().into(),
    );
}

fn set_channel_open_context_hash(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) {
    use crate::tempo::precompile::TIP20_CHANNEL_RESERVE_ADDRESS;

    let Some(hash) = tx.unique_tx_identifier else {
        return;
    };
    evm.state_mut().tstore(
        &TIP20_CHANNEL_RESERVE_ADDRESS,
        &U256::from(3),
        &U256::from_be_bytes(hash.0),
    );
}

/// Validates an existing access key before exposing it through transient storage.
fn validate_existing_keychain_transaction(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
) -> HandlerResult<()> {
    use crate::tempo::precompile::account_keychain::AccountKeychain;
    use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx, TempoPrecompileError};

    let hardfork = evm.config_spec_id();
    let Some((caller, key_id, expected_sig_type, requires_admin)) =
        tx.tempo_fields.as_ref().and_then(|fields| {
            if !fields.is_keychain {
                return None;
            }
            let key_id = fields.key_id?;
            let signed_authorization = fields
                .key_auth
                .as_ref()
                .and_then(|auth| auth.signed_authorization.as_ref());
            if signed_authorization.is_some_and(|signed| signed.authorization.key_id == key_id) {
                return None;
            }

            let expected_sig_type = (hardfork.is_t1() || fields.key_auth.is_some())
                .then_some(tempo_sig_type_u8(fields.sig_type));
            Some((
                tx.caller,
                key_id,
                expected_sig_type,
                signed_authorization.is_some(),
            ))
        })
    else {
        return Ok(());
    };

    let timestamp = evm.block().timestamp.saturating_to::<u64>();
    let mut storage = LeafageStorageProvider::new_max_gas(evm, hardfork);
    let validation = StorageCtx::enter(&mut storage, || {
        AccountKeychain::new().validate_keychain_authorization(
            caller,
            key_id,
            timestamp,
            expected_sig_type,
        )
    });
    drop(storage);

    // Writer: handler.rs:1324-1340.
    let key = validation.map_err(|error| match error {
        TempoPrecompileError::Fatal(reason) => custom(reason),
        error => TempoInvalidTransaction::KeychainValidationFailed {
            reason: writer_keychain_error_debug(&error),
        }
        .into(),
    })?;
    if requires_admin && !key.is_admin {
        return Err(TempoInvalidTransaction::AccessKeyCannotAuthorizeOtherKeys.into());
    }

    set_keychain_transaction_key(evm, key_id);
    Ok(())
}

/// Formats a keychain validation error like writer's `format!("{e:?}")` on its
/// typed precompile error, e.g. `AccountKeychainError(KeyNotFound(KeyNotFound))`.
fn writer_keychain_error_debug(error: &crate::tempo::precompile::TempoPrecompileError) -> String {
    use crate::tempo::precompile::TempoPrecompileError;
    use alloy::sol_types::SolInterface;
    use tempo_contracts::precompiles::AccountKeychainError;

    if let TempoPrecompileError::Revert(data) = error {
        if let Ok(error) = AccountKeychainError::abi_decode(data) {
            return format!("AccountKeychainError({error:?})");
        }
    }
    format!("{error:?}")
}

/// Stateless checks on a signed key authorization, in writer's order and with
/// its errors (handler.rs:1838-2023, validate_env). Signature-less legacy
/// gas-only input is not validated.
fn validate_signed_key_authorization(evm: &TempoEvm<'_>, tx: &TempoTxEnv) -> HandlerResult<()> {
    let Some(fields) = tx.tempo_fields.as_ref() else {
        return Ok(());
    };
    let Some(signed) = fields
        .key_auth
        .as_ref()
        .and_then(|auth| auth.signed_authorization.as_ref())
    else {
        return Ok(());
    };
    let hardfork = evm.config_spec_id();
    let chain_id = evm.version().chain_id;
    let caller = tx.caller;
    let authorization = &signed.authorization;
    let invalid = |reason: &str| -> HandlerError {
        TempoInvalidTransaction::KeychainValidationFailed {
            reason: reason.to_string(),
        }
        .into()
    };
    let recover_signer = || {
        signed
            .recover_signer()
            .map_err(|_| {
                HandlerError::from(TempoInvalidTransaction::KeyAuthorizationSignatureRecoveryFailed)
            })
    };

    if authorization.key_type == crate::tempo::fee_payer::SignatureType::ConfigurableAccount
        && !hardfork.is_t14()
    {
        return Err(configurable::invalid(
            "configurable account is unavailable in this execution context",
        ));
    }
    let mut same_tx_auth_use = false;
    if fields.is_keychain {
        same_tx_auth_use = fields.key_id == Some(authorization.key_id);
        if !same_tx_auth_use && !hardfork.is_t6() {
            return Err(TempoInvalidTransaction::AccessKeyCannotAuthorizeOtherKeys.into());
        }
        if same_tx_auth_use
            && hardfork.is_t3()
            && fields.sig_type != signature_type_to_tempo(authorization.key_type)
        {
            return Err(invalid(
                "key authorization key_type does not match the keychain signature type",
            ));
        }
    }

    if (authorization.is_admin || authorization.account.is_some()) && !hardfork.is_t6() {
        return Err(invalid(
            "T6 key authorization fields are not active before T6",
        ));
    }
    if hardfork.is_t6()
        && authorization
            .account
            .is_some_and(|account| account != caller)
    {
        return Err(invalid(if authorization.is_admin {
            "admin key authorization account mismatch"
        } else {
            "key authorization account mismatch"
        }));
    }
    if authorization.is_admin
        && (authorization.expiry.is_some()
            || authorization.limits.is_some()
            || authorization.allowed_calls.is_some())
    {
        return Err(invalid(
            "admin key authorizations cannot carry expiry, limits, or call scopes",
        ));
    }

    if !hardfork.is_t6() {
        let signer = recover_signer()?;
        if signer != caller {
            return Err(TempoInvalidTransaction::KeyAuthorizationNotSignedByRoot {
                    expected: caller,
                    actual: signer,
                }.into());
        }
    }

    // T1C+ requires an exact chain ID; before that 0 is a wildcard.
    if (hardfork.is_t1c() || authorization.chain_id != 0) && authorization.chain_id != chain_id {
        return Err(TempoInvalidTransaction::KeyAuthorizationChainIdMismatch {
                expected: chain_id,
                got: authorization.chain_id,
            }.into());
    }

    if authorization.witness.is_some() && !hardfork.is_t5() {
        return Err(invalid(
            "key authorization witnesses are not active before T5",
        ));
    }

    if !hardfork.is_t3() {
        if authorization
            .limits
            .as_ref()
            .is_some_and(|limits| limits.iter().any(|limit| limit.period != 0))
        {
            return Err(invalid("periodic token limits are not active before T3"));
        }
        if authorization.allowed_calls.is_some() {
            return Err(invalid("call scopes are not active before T3"));
        }
    }

    if hardfork.is_t6() {
        let signer = recover_signer()?;
        if signer != caller && authorization.account.is_none() {
            return Err(invalid("admin-signed key authorization account mismatch"));
        }
        if signer == caller && fields.is_keychain && !same_tx_auth_use {
            return Err(invalid(
                "root-signed key authorization must use root transaction signature",
            ));
        }
        if signer != caller {
            if !fields.is_keychain || fields.key_id != Some(signer) {
                return Err(invalid(
                    "admin-signed key authorization must be signed by transaction key",
                ));
            }
            if signature_type_to_tempo(signed.signature.signature_type()) != fields.sig_type {
                return Err(invalid(
                    "admin-signed key authorization signature type does not match transaction key signature type",
                ));
            }
        }
    }

    Ok(())
}

const fn tempo_sig_type_u8(signature_type: TempoSigType) -> u8 {
    match signature_type {
        TempoSigType::Secp256k1 => 0,
        TempoSigType::P256 => 1,
        TempoSigType::WebAuthn => 2,
        TempoSigType::ConfigurableAccount => 3,
    }
}

/// Sets `transaction_key` in AccountKeychain's fork-dependent transient slot.
///
/// Writer does this in `validate_against_state_and_deduct_caller` (handler.rs:1128-1133)
/// when the transaction uses a Keychain signature. TIP20 `authorize_transfer` and
/// `authorize_approve` check `transaction_key`: when it's non-zero, spending limits
/// for that access key are enforced.
#[inline]
fn set_keychain_transaction_key(evm: &mut TempoEvm<'_>, key_id: Address) {
    use crate::tempo::precompile::{account_keychain::transient_slots, ACCOUNT_KEYCHAIN_ADDRESS};

    let (transaction_key_slot, _) = transient_slots(evm.config_spec_id());
    evm.state_mut().tstore(
        &ACCOUNT_KEYCHAIN_ADDRESS,
        &U256::from(transaction_key_slot),
        &key_id.into_word().into(),
    );
}


/// Applies a complete signed key authorization carried by an AA RPC simulation.
/// Its stateless checks run earlier in `validate_signed_key_authorization`.
/// Signature-less legacy objects remain gas-only and are intentionally ignored here.
fn apply_signed_key_authorization(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
    mut init_gas: Option<&mut InitialAndFloorGas>,
) -> HandlerResult<()> {
    use crate::tempo::fee_payer::SignatureType;
    use crate::tempo::precompile::account_keychain::{AccountKeychain, IAccountKeychain};
    use crate::tempo::precompile::{
        LeafageStorageProvider, PrecompileStorageProvider, StorageCtx, TempoPrecompileError,
    };

    let Some(signed) = tx
        .tempo_fields
        .as_ref()
        .and_then(|fields| fields.key_auth.as_ref()?.signed_authorization.clone())
    else {
        return Ok(());
    };

    let hardfork = evm.config_spec_id();
    let caller = tx.caller;
    let timestamp = evm.block().timestamp.saturating_to::<u64>();
    let authorization = &signed.authorization;
    let signer = signed
        .recover_signer()
        .map_err(|_| TempoInvalidTransaction::KeyAuthorizationSignatureRecoveryFailed)?;
    let authorization_sig_type = signed.signature.signature_type();

    // T14 strips legacy admin privileges. A non-root grant signer cannot pass
    // the writer's active-admin check, including same-transaction auth-and-use.
    if hardfork.is_t14() && signer != caller {
        return Err(TempoInvalidTransaction::KeyAuthorizationNotSignedByRoot {
            expected: caller,
            actual: signer,
        }
        .into());
    }
    let signature_type = match authorization.key_type {
        SignatureType::Secp256k1 => IAccountKeychain::SignatureType::Secp256k1,
        SignatureType::P256 => IAccountKeychain::SignatureType::P256,
        SignatureType::WebAuthn => IAccountKeychain::SignatureType::WebAuthn,
        SignatureType::ConfigurableAccount => IAccountKeychain::SignatureType::ConfigurableAccount,
    };
    let limits = authorization
        .limits
        .as_ref()
        .map(|limits| {
            limits
                .iter()
                .map(|limit| IAccountKeychain::TokenLimit {
                    token: limit.token,
                    amount: limit.limit,
                    period: limit.period,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let allowed_calls = authorization
        .allowed_calls
        .as_ref()
        .map(|scopes| {
            scopes
                .iter()
                .map(|scope| IAccountKeychain::CallScope {
                    target: scope.target,
                    selectorRules: scope
                        .selector_rules
                        .iter()
                        .map(|rule| IAccountKeychain::SelectorRule {
                            selector: rule.selector,
                            recipients: rule.recipients.clone(),
                        })
                        .collect(),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let meter_t1_authorization =
        init_gas.is_some() && hardfork.is_t1() && !hardfork.is_t1b();
    let gas_limit = if meter_t1_authorization {
        tx.gas_limit()
            .saturating_sub(init_gas.as_deref().unwrap().initial_regular_gas)
    } else {
        u64::MAX
    };
    let checkpoint = meter_t1_authorization.then(|| evm.state().checkpoint());
    let features = evm.version().features;

    let provider_gas_params = if meter_t1_authorization {
        // Only the SSTORE set and warm read costs are metered.
        let full = evm.version().gas_params;
        let mut table = full;
        for id in (0..GasId::COUNT).filter_map(GasId::from_usize) {
            table[id] = 0;
        }
        for id in [GasId::SstoreSetWithoutLoadCost, GasId::WarmStorageReadCost] {
            table[id] = full[id];
        }
        table
    } else {
        evm.version().gas_params
    };

    let mut gas = GasTracker::new(gas_limit);
    let mut storage = LeafageStorageProvider::new(evm, &mut gas, hardfork, false);
    storage.set_gas_params(provider_gas_params);
    storage.set_tip1060_storage_credits(false);
    let result = StorageCtx::enter(&mut storage, || -> crate::tempo::precompile::Result<()> {
        let mut keychain = AccountKeychain::new();

        if signer != caller {
            keychain
                .validate_keychain_authorization(
                    caller,
                    signer,
                    timestamp,
                    Some(authorization_sig_type as u8),
                )?;
            if !keychain.is_admin_key(caller, signer)? {
                return Err(TempoPrecompileError::Fatal(
                    "key authorization signer is not an active admin key".into(),
                ));
            }
        }

        if authorization.is_admin {
            keychain
                .authorize_admin_key_authorization(
                    caller,
                    authorization.key_id,
                    signature_type,
                    authorization.witness,
                )
        } else if hardfork.is_t3() {
            // writer: handler.rs, before `authorize_key`.
            keychain.ensure_no_stale_call_scopes(caller, authorization.key_id, &allowed_calls)?;
            keychain
                .authorize_key_with_restrictions(
                    caller,
                    authorization.key_id,
                    signature_type,
                    IAccountKeychain::KeyRestrictions {
                        expiry: authorization.expiry.unwrap_or(u64::MAX),
                        enforceLimits: authorization.limits.is_some(),
                        limits,
                        allowAnyCalls: authorization.allowed_calls.is_none(),
                        allowedCalls: allowed_calls,
                    },
                    authorization.witness,
                )
        } else {
            keychain
                .authorize_key(
                    caller,
                    IAccountKeychain::authorizeKey_0Call {
                        keyId: authorization.key_id,
                        signatureType: signature_type,
                        expiry: authorization.expiry.unwrap_or(u64::MAX),
                        enforceLimits: authorization.limits.is_some(),
                        limits: limits
                            .into_iter()
                            .map(|limit| IAccountKeychain::LegacyTokenLimit {
                                token: limit.token,
                                amount: limit.amount,
                            })
                            .collect(),
                    },
                )
        }
    });
    let gas_used = storage.gas_used();
    drop(storage);

    match result {
        Ok(()) => {
            if checkpoint.is_some() {
                let init_gas = init_gas.as_deref_mut().unwrap();
                init_gas.initial_regular_gas = init_gas.initial_regular_gas.saturating_add(gas_used);
            }
            Ok(())
        }
        Err(TempoPrecompileError::OutOfGas) if meter_t1_authorization => {
            evm.state_mut().rollback(checkpoint.unwrap(), features);
            // Execution then halts with OOG (oog_frame_result_if_intrinsic_exceeds_limit).
            init_gas.unwrap().initial_regular_gas = u64::MAX;
            Ok(())
        }
        Err(error) => {
            if let Some(checkpoint) = checkpoint {
                evm.state_mut().rollback(checkpoint, features);
            }
            if hardfork.is_t14() {
                return Err(match error {
                    TempoPrecompileError::Fatal(reason) => custom(reason),
                    error => {
                        use alloy::sol_types::SolInterface;
                        use tempo_contracts::precompiles::AccountKeychainError;
                        let reason = match &error {
                            TempoPrecompileError::Revert(data) => {
                                AccountKeychainError::abi_decode(data)
                                    .map(|decoded| format!("Account keychain error: {decoded:?}"))
                                    .unwrap_or_else(|_| error.to_string())
                            }
                            _ => error.to_string(),
                        };
                        TempoInvalidTransaction::KeychainPrecompileError(reason).into()
                    }
                });
            }
            Err(rejected(format!("key authorization failed: {error}")))
        }
    }
}


const fn signature_type_to_tempo(
    signature_type: crate::tempo::fee_payer::SignatureType,
) -> TempoSigType {
    match signature_type {
        crate::tempo::fee_payer::SignatureType::Secp256k1 => TempoSigType::Secp256k1,
        crate::tempo::fee_payer::SignatureType::P256 => TempoSigType::P256,
        crate::tempo::fee_payer::SignatureType::WebAuthn => TempoSigType::WebAuthn,
        crate::tempo::fee_payer::SignatureType::ConfigurableAccount => {
            TempoSigType::ConfigurableAccount
        }
    }
}

/// Builds the out-of-gas result for a transaction whose intrinsic gas ended up
/// above its gas limit after validation: pre-T1B, a metered key authorization
/// that runs out of gas raises it to `u64::MAX`. Such a transaction consumes
/// its gas limit and executes no call, so a CREATE does not bump the nonce.
///
/// Ported from Tempo writer: handler.rs `oog_frame_result_if_intrinsic_exceeds_limit`.
fn oog_frame_result_if_intrinsic_exceeds_limit(
    tx: &TempoTxEnv,
    init_and_floor_gas: &InitialAndFloorGas,
) -> Option<MessageResult<TempoEvmTypes>> {
    let gas_limit = tx.gas_limit();
    if gas_limit >= init_and_floor_gas.initial_regular_gas {
        return None;
    }
    Some(MessageResult::<TempoEvmTypes> {
        stop: InstrStop::OutOfGas,
        gas: GasTracker::from_parts(gas_limit, 0, 0),
        ..MessageResult::<TempoEvmTypes>::default()
    })
}

/// Executes one call against `gas` (the per-call transaction-level gas): the
/// first frame, its execution, and the settlement of its gas into `gas`.
/// A CREATE bumps the caller nonce before its frame, as revm frame creation does.
fn execute_single_call(
    evm: &mut TempoEvm<'_>,
    caller: Address,
    to: TxKind,
    input: &Bytes,
    value: U256,
    mut gas: GasTracker,
) -> HandlerResult<MessageResult<TempoEvmTypes>> {
    let execution_gas = gas.remaining();
    let reservoir = gas.reservoir();
    let mut create_nonce = 0;
    if to.is_create() {
        let mut account = evm.state_mut().account(&caller)?;
        create_nonce = account.nonce();
        if !account.bump_nonce() {
            // An exhausted creator nonce returns without executing initcode.
            return Ok(MessageResult::<TempoEvmTypes> {
                stop: InstrStop::Return,
                gas,
                ..MessageResult::<TempoEvmTypes>::default()
            });
        }
    }
    let frame =
        ethereum::prepare_initial_frame(evm, caller, create_nonce, to, input, value, &mut gas)?;
    Ok(ethereum::execute_initial_frame(
        evm,
        frame,
        &mut gas,
        execution_gas,
        reservoir,
    )?)
}

/// Executes a batch of AA calls atomically.
///
/// Each sub-call gets its own transaction-level [`GasTracker`] whose limit is the
/// batch's remaining gas plus the current reservoir.
fn execute_multi_call(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
    gas: GasTracker,
    calls: &[TempoCall],
) -> HandlerResult<MessageResult<TempoEvmTypes>> {
    let gas_limit = gas.remaining();
    let mut remaining_gas = gas.remaining();
    let mut reservoir = gas.reservoir();
    let mut accumulated_gas_refund: i64 = 0;

    if let Some(frame_result) =
        prevalidate_keychain_call_scopes(evm, tx, calls, &mut remaining_gas)?
    {
        return Ok(frame_result);
    }

    let checkpoint = evm.state().checkpoint();
    let features = evm.version().features;

    let mut final_result: Option<MessageResult<TempoEvmTypes>> = None;

    for call in calls {
        // The writer prewarms each target before entering its frame.
        if let Some(target) = call.to.to() {
            evm.state_mut().prewarm(target);
        }

        // No additional initial gas: the batch intrinsic gas was deducted upfront.
        let call_gas = GasTracker::new_with_execution_gas_and_reservoir(remaining_gas, reservoir);
        let mut frame_result =
            execute_single_call(evm, tx.caller, call.to, &call.input, call.value, call_gas)?;

        if !frame_result.is_success() {
            evm.state_mut().rollback(checkpoint, features);

            // The rollback also undid the nonce bump of a first CREATE that uses the
            // protocol nonce (nonce_key == 0). Re-bump it to match writer behavior
            // (burn the nonce even on failed CREATE). With 2D nonces, NonceManager
            // handles replay protection, so the protocol nonce is not burned.
            let uses_protocol_nonce = tx
                .tempo_fields
                .as_ref()
                .map(|f| f.nonce_key.is_zero())
                .unwrap_or(true);
            if uses_protocol_nonce && calls.first().map(|c| c.to.is_create()).unwrap_or(false) {
                if let Ok(mut acc) = evm.state_mut().account(&tx.caller) {
                    acc.bump_nonce();
                }
            }

            // A revert keeps its unused gas; a halt has consumed all of it. No
            // refund remains, and the reservoir returns to its pre-batch value.
            frame_result.gas =
                GasTracker::from_parts(gas_limit, frame_result.gas.remaining(), gas.reservoir());
            return Ok(frame_result);
        }

        accumulated_gas_refund =
            accumulated_gas_refund.saturating_add(frame_result.gas.refunded());
        remaining_gas = frame_result.gas.remaining();
        reservoir = frame_result.gas.reservoir();

        final_result = Some(frame_result);
    }

    let mut result = final_result.ok_or_else(|| custom("No calls executed in batch"))?;

    result.gas = GasTracker::from_parts(gas_limit, remaining_gas, reservoir);
    result.gas.record_refund(accumulated_gas_refund);

    Ok(result)
}

/// Validates every AA call against the acting access key's T3+ scope tree.
fn prevalidate_keychain_call_scopes(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
    calls: &[TempoCall],
    remaining_gas: &mut u64,
) -> HandlerResult<Option<MessageResult<TempoEvmTypes>>> {
    use crate::tempo::precompile::account_keychain::AccountKeychain;
    use crate::tempo::precompile::{LeafageStorageProvider, PrecompileStorageProvider, StorageCtx};
    use evm2::precompiles::PrecompileError;

    let hardfork = evm.config_spec_id();
    let Some((account, key_id)) = tx
        .tempo_fields
        .as_ref()
        .filter(|fields| hardfork.is_t3() && fields.is_keychain)
        .and_then(|fields| Some((tx.caller, fields.key_id?)))
    else {
        return Ok(None);
    };
    if calls.is_empty() {
        return Err(rejected("AA calls list cannot be empty"));
    }

    let mut gas = GasTracker::new(*remaining_gas);
    let mut storage = LeafageStorageProvider::new(evm, &mut gas, hardfork, false);
    let validation = StorageCtx::enter(&mut storage, || {
        let keychain = AccountKeychain::new();
        for call in calls {
            keychain.validate_call_scope_for_transaction(
                account,
                key_id,
                &call.to,
                call.input.as_ref(),
            )?;
        }
        crate::tempo::precompile::Result::<()>::Ok(())
    });
    let gas_used = storage.gas_used();
    drop(storage);

    match validation {
        Ok(()) => {
            *remaining_gas = remaining_gas.saturating_sub(gas_used);
            Ok(None)
        }
        Err(error) => {
            let gas_limit = *remaining_gas;
            let (stop, output, remaining) = match error.into_precompile_result() {
                Err(PrecompileError::Revert(output)) => {
                    *remaining_gas = remaining_gas.saturating_sub(gas_used);
                    (InstrStop::Revert, output, *remaining_gas)
                }
                // `TempoPrecompileError::OutOfGas` is the only halt it produces.
                Err(PrecompileError::Halt(_)) => (InstrStop::OutOfGas, Bytes::new(), 0),
                Err(PrecompileError::Fatal(reason)) => return Err(custom(reason.to_string())),
                Err(error) => return Err(custom(error.to_string())),
                Ok(_) => unreachable!("precompile errors cannot produce success"),
            };
            Ok(Some(MessageResult::<TempoEvmTypes> {
                stop,
                gas: GasTracker::from_parts(gas_limit, remaining, 0),
                output,
                ..MessageResult::<TempoEvmTypes>::default()
            }))
        }
    }
}


/// Validates and calculates initial transaction gas for AA transactions.
///
/// Computes intrinsic gas for the batch (base stipend + signature + per-call costs +
/// key auth + authorization list + 2D nonce gas) then validates gas_limit is sufficient.
///
/// Ported from Tempo writer: crates/revm/src/handler.rs `validate_aa_initial_tx_gas`.
fn validate_aa_initial_tx_gas(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
) -> HandlerResult<InitialAndFloorGas> {
    let hardfork = evm.config_spec_id();

    let gas_params = evm.version().gas_params;
    let gas_limit = tx.gas_limit();
    let nonce = tx.nonce();

    let tempo_fields = tx
        .tempo_fields
        .as_ref()
        .expect("validate_aa_initial_tx_gas called for non-AA transaction");

    let nonce_key = tempo_fields.nonce_key;

    // Validate initcode size for CREATE calls (EIP-3860).
    let max_initcode_size = evm.version().max_initcode_size;
    for call in &tempo_fields.aa_calls {
        if call.to.is_create() && call.input.len() > max_initcode_size {
            return Err(rejected(format!(
                "initcode size {} exceeds max {}",
                call.input.len(),
                max_initcode_size
            )));
        }
    }

    // Calculate batch intrinsic gas.
    let mut batch_gas = calculate_aa_batch_intrinsic_gas(tempo_fields, &gas_params, tx, hardfork)?;

    // RPC preparation places the selected 2D nonce in tx.base.nonce. Use that
    // execution nonce here, not the caller's protocol nonce or a second DB read.
    let mut nonce_2d_gas: u64 = 0;

    if hardfork.is_t1() {
        if nonce_key == TEMPO_EXPIRING_NONCE_KEY {
            batch_gas.initial_regular_gas += EXPIRING_NONCE_GAS;
        } else if nonce == 0 {
            batch_gas.initial_regular_gas += gas_params.get(GasId::NewAccountCost);
        } else if !nonce_key.is_zero() {
            batch_gas.initial_regular_gas += hardfork.gas_existing_nonce_key();
        }
    } else if !nonce_key.is_zero() {
        nonce_2d_gas = if nonce == 0 {
            hardfork.gas_new_nonce_key()
        } else {
            hardfork.gas_existing_nonce_key()
        };
    }

    if hardfork.is_t0() {
        batch_gas.initial_regular_gas += nonce_2d_gas;
    }

    // A CREATE using a non-zero nonce key does not consume the protocol nonce
    // until frame creation. A caller whose protocol nonce is still zero therefore
    // incurs the fresh-account surcharge in addition to the 2D nonce charge.
    let first_create = tempo_fields
        .aa_calls
        .first()
        .is_some_and(|c| c.to.is_create());
    let extra = configurable::role_and_target_gas(evm, tx)?;
    batch_gas.initial_regular_gas = batch_gas.initial_regular_gas.saturating_add(extra);
    if !nonce_key.is_zero() && first_create {
        let mut caller = evm.state_mut().account(&tx.caller)?;
        caller.warm();
        let protocol_nonce = caller.nonce();
        if protocol_nonce == 0 {
            batch_gas.initial_regular_gas += gas_params.get(GasId::NewAccountCost);
        }
    }

    // Writer: handler.rs:2432-2440. The EIP-7623 floor is checked by the caller.
    ethereum::validate_intrinsic_gas(gas_limit, batch_gas.initial_regular_gas, 0)?;

    if !hardfork.is_t0() {
        batch_gas.initial_regular_gas += nonce_2d_gas;
    }

    Ok(batch_gas)
}

// ---------------------------------------------------------------------------
// Signature gas helpers — ported from Tempo writer: crates/revm/src/handler.rs
// ---------------------------------------------------------------------------

/// Additional gas for a primitive signature type (beyond base 21k).
/// Ported from Tempo writer: `primitive_signature_verification_gas`.
#[inline]
fn primitive_sig_gas(
    sig_type: TempoSigType,
    webauthn_data_size: usize,
    hardfork: TempoHardfork,
) -> u64 {
    match sig_type {
        TempoSigType::Secp256k1 | TempoSigType::ConfigurableAccount => 0,
        TempoSigType::P256 => P256_VERIFY_GAS,
        TempoSigType::WebAuthn => {
            // The RPC template contains 37 authenticator bytes and nonzero client JSON.
            // v1.19 prices every authenticator byte as nonzero; older fixtures use 36 zeros.
            const CLIENT_JSON: &str = r#"{"type":"webauthn.get","challenge":"","origin":""}"#;
            let size = webauthn_data_size.max(37 + CLIENT_JSON.len()) as u64;
            let zero_bytes = if hardfork.is_t14() { 0 } else { 36 };
            P256_VERIFY_GAS + (4 * size - 3 * zero_bytes) * gas_params_tx_token_cost()
        }
    }
}

/// Additional gas for a real primitive signature (beyond base 21k).
/// Ported from Tempo writer: `primitive_signature_verification_gas`.
#[inline]
fn primitive_signature_gas(signature: &crate::tempo::fee_payer::PrimitiveSignature) -> u64 {
    use crate::tempo::fee_payer::PrimitiveSignature;

    match signature {
        PrimitiveSignature::Secp256k1(_) => 0,
        PrimitiveSignature::P256(_) => P256_VERIFY_GAS,
        PrimitiveSignature::WebAuthn(signature) => {
            P256_VERIFY_GAS
                + get_tokens_in_calldata_istanbul(&signature.webauthn_data)
                    * gas_params_tx_token_cost()
        }
    }
}

/// Returns the standard tx token cost (4 gas per token).
/// Note: non-zero bytes cost 16 gas each = 4 tokens * 4 gas/token.
/// `get_tokens_in_calldata_istanbul` already converts bytes to tokens.
#[inline]
fn gas_params_tx_token_cost() -> u64 {
    4
}

/// Calldata tokens: one per zero byte, four per non-zero byte (EIP-2028).
#[inline]
fn get_tokens_in_calldata_istanbul(input: &[u8]) -> u64 {
    let zero_bytes = input.iter().filter(|byte| **byte == 0).count() as u64;
    zero_bytes + (input.len() as u64 - zero_bytes) * 4
}

/// Gas for AA transaction signature (may include Keychain overhead).
#[inline]
fn tempo_sig_gas(fields: &TempoTxFields, hardfork: TempoHardfork) -> u64 {
    let base = fields.configurable_signature.as_ref().map_or_else(
        || primitive_sig_gas(fields.sig_type, fields.webauthn_data_size, hardfork),
        |signature| {
            signature
                .intrinsic_verification_gas()
                .expect("bounded quorum")
        },
    );
    if fields.is_keychain {
        base + KEYCHAIN_VALIDATION_GAS
    } else {
        base
    }
}

// Call-scope helper-gas constants (TIP-1046, T4+).
const BASE_SCOPE_GAS: u64 = 5_000;
const TARGET_SCOPE_GAS: u64 = 7_000;
const SELECTOR_SCOPE_GAS: u64 = 7_000;
const RECIPIENT_SCOPE_GAS: u64 = 5_000;

/// Counts the `KeyAuthorization` SSTORE-set rows charged by the dynamic path,
/// per `ScopeCounts` and active spec. Mirrors writer
/// `call_scope_storage_slots(KeyAuthorization, TempoHardfork)`.
///
/// - `has_allowed_calls = false`: 0 (key is unrestricted, no scope tree).
/// - empty `allowedCalls`: 1 (account mode write).
/// - non-empty `allowedCalls` (`spec.is_t3()` only):
///     - T3: `1 + scopes*3 + selectors*3 + constrained_selectors + recipients*2`
///       (counts every persisted row).
///     - T4: `1 + scopes*2 + 1 + selectors*2 + selector_sets + constrained_selectors + recipients*2`
///       (only storage-creating rows; same-tx set-length rewrites are not
///       re-counted).
#[inline]
fn call_scope_storage_slots(s: &ScopeCounts, spec: TempoHardfork) -> u64 {
    if !s.has_allowed_calls {
        return 0;
    }
    if s.scopes == 0 {
        return 1;
    }
    let scopes = s.scopes as u64;
    let selectors = s.selectors as u64;
    let selector_sets = s.selector_sets as u64;
    let constrained = s.constrained_selectors as u64;
    let recipients = s.recipients as u64;

    if spec.is_t4() {
        1 + scopes * 2 + 1 + selectors * 2 + selector_sets + constrained + recipients * 2
    } else {
        // T3
        1 + scopes * 3 + selectors * 3 + constrained + recipients * 2
    }
}

/// Unpriced bookkeeping gas around the scope tree (T4+). Mirrors writer
/// `call_scope_extra_gas(KeyAuthorization)`:
/// `BASE + TARGET*targets + SELECTOR*selectors + RECIPIENT*recipients`.
/// `BASE_SCOPE_GAS` is always charged even when `allowed_calls` is `None`.
#[inline]
fn call_scope_extra_gas(s: &ScopeCounts) -> u64 {
    if !s.has_allowed_calls {
        return BASE_SCOPE_GAS;
    }
    BASE_SCOPE_GAS
        + TARGET_SCOPE_GAS.saturating_mul(s.scopes as u64)
        + SELECTOR_SCOPE_GAS.saturating_mul(s.selectors as u64)
        + RECIPIENT_SCOPE_GAS.saturating_mul(s.recipients as u64)
}

/// Key authorization gas calculation. Four active branches matching writer
/// `calculate_key_authorization_gas`:
///
/// - **Pre-T1B**: heuristic constants `KEY_AUTH_BASE_GAS + sig_gas + n × KEY_AUTH_PER_LIMIT_GAS`.
/// - **T1B-T2**: precise storage cost: `sig_gas + sload + sstore × (1 + n) + BUFFER`.
/// - **T3**: T1B-T2 with `limit_slots = n × 2` (T3 stores periodic-limit meta
///   in a second slot) and `+ sstore × call_scope_storage_slots(T3)`.
/// - **T4**: T3 with the T4 `call_scope_storage_slots` formula and
///   `+ call_scope_extra_gas` (BASE/TARGET/SELECTOR/RECIPIENT surcharges).
///
/// TIP-1016 state gas is NOT implemented: writer gates it under
/// `cfg_env.enable_amsterdam_eip8037` which is disabled on mainnet, so
/// state_gas is 0 at T4 activation.
///
/// `scope_counts` is `ScopeCounts::default()` for keys without call scopes,
/// which is byte-accurate vs writer for that case. Once tx-envelope parsing
/// fills `scope_counts` from `KeyAuthorization.allowedCalls`, call-scope tx
/// will also be byte-accurate.
///
/// `signature_gas` is the authorization signature's verification gas beyond
/// base 21k (writer `primitive_signature_verification_gas`).
#[inline]
fn key_auth_gas(
    signature_gas: u64,
    num_limits: u32,
    scope_counts: &ScopeCounts,
    has_witness: bool,
    is_admin: bool,
    gas_params: &GasParams,
    hardfork: TempoHardfork,
) -> u64 {
    let sig_gas = ECRECOVER_GAS + signature_gas;
    let num_limits = num_limits as u64;

    if !hardfork.is_t1b() {
        // Pre-T1B: heuristic constants.
        return KEY_AUTH_BASE_GAS + sig_gas + num_limits * KEY_AUTH_PER_LIMIT_GAS;
    }

    const BUFFER: u64 = 2_000;
    let mut sstore_cost = gas_params.get(GasId::SstoreSetWithoutLoadCost);
    if hardfork.is_t7() {
        // Key authorization writes are charged only through intrinsic gas, so
        // add the TIP-1060 creditable portion hidden by the T7 gas table.
        sstore_cost = sstore_cost.saturating_add(245_000);
    }
    let sload_cost = gas_params.get(GasId::WarmStorageReadCost)
        + gas_params.get(GasId::ColdStorageAdditionalCost);

    // T3+ stores 2 slots per spending limit (remaining + packed period meta).
    let limit_slots = if hardfork.is_t3() {
        num_limits.saturating_mul(2)
    } else {
        num_limits
    };

    // T3+ adds call-scope storage rows.
    let scope_slots = if hardfork.is_t3() {
        call_scope_storage_slots(scope_counts, hardfork)
    } else {
        0
    };

    let mut total =
        sig_gas + sload_cost + sstore_cost * (1 + limit_slots + scope_slots) + BUFFER;

    // T4+: bookkeeping surcharge around the scope tree.
    if hardfork.is_t4() {
        total = total.saturating_add(call_scope_extra_gas(scope_counts));
    }

    if has_witness {
        total = total.saturating_add(sload_cost + KEY_AUTH_EXTRA_EVENT_BUFFER);
    }

    if hardfork.is_t6() && is_admin {
        total = total.saturating_add(KEY_AUTH_EXTRA_EVENT_BUFFER);
    }

    total
}

/// Computes intrinsic gas for an AA batch transaction.
///
/// Ported from Tempo writer `calculate_aa_batch_intrinsic_gas`.
/// Gas components:
/// 1. Base stipend (21k)
/// 2. Signature verification gas (based on sig_type from request)
/// 3. Per-call cold account access cost
/// 4. Authorization list costs (EIP-7702 + per-auth signature + TIP-1000)
/// 5. Key authorization costs (if present)
/// 6. Per-call calldata + CREATE costs
/// 7. Access list costs
/// 8. Floor gas (EIP-7623)
fn calculate_aa_batch_intrinsic_gas(
    fields: &TempoTxFields,
    gas_params: &GasParams,
    tx: &TempoTxEnv,
    hardfork: TempoHardfork,
) -> HandlerResult<InitialAndFloorGas> {
    let calls = &fields.aa_calls;
    let mut gas = InitialAndFloorGas::default();

    // 1. Base stipend (21k).
    gas.initial_regular_gas += gas_params.get(GasId::TxBaseStipend);

    // 2. Signature verification gas.
    gas.initial_regular_gas += tempo_sig_gas(fields, hardfork);

    // 3. Per-call cold account access.
    let cold_account_cost =
        gas_params.get(GasId::WarmStorageReadCost) + gas_params.cold_account_additional_cost();
    if !hardfork.is_t14() {
        gas.initial_regular_gas += cold_account_cost * calls.len().saturating_sub(1) as u64;
    }

    // 4. Authorization list costs (tempo_authorization_list only, same as writer).
    // Writer uses aa_env.tempo_authorization_list for ALL auth costs in AA path,
    // NOT TxEnv.authorization_list.
    let auth_list = &fields.auth_list;
    gas.initial_regular_gas +=
        auth_list.len() as u64 * gas_params.get(GasId::TxEip7702PerEmptyAccountCost);

    for auth in auth_list {
        let auth_sig_gas = if let Some(signed) = &auth.signed_authorization {
            use crate::tempo::fee_payer::TempoSignature;
            primitive_signature_gas(match &signed.signature {
                TempoSignature::Primitive(signature) => signature,
                TempoSignature::Keychain(signature) => &signature.signature,
            })
        } else {
            primitive_sig_gas(auth.sig_type, 0, hardfork)
        };
        gas.initial_regular_gas += if auth.is_keychain {
            auth_sig_gas + KEYCHAIN_VALIDATION_GAS
        } else {
            auth_sig_gas
        };
        // TIP-1000: auth with nonce==0 incurs 250k account creation cost.
        if auth.nonce == 0 {
            gas.initial_regular_gas += tip1000_auth_account_creation_gas(gas_params, hardfork);
        }
    }

    // 5. Key authorization costs (if present). Legacy gas-only input has no
    // signature, so it keeps the mock WebAuthn size.
    if let Some(ka) = &fields.key_auth {
        let ka_sig_gas = ka.signed_authorization.as_ref().map_or_else(
            || primitive_sig_gas(ka.sig_type, 0, hardfork),
            |signed| match &signed.signature {
                crate::tempo::fee_payer::GrantSignature::Primitive(signature) => {
                    primitive_signature_gas(signature)
                }
                crate::tempo::fee_payer::GrantSignature::Configurable(sig)
                | crate::tempo::fee_payer::GrantSignature::Simulated(sig) => {
                    sig.intrinsic_verification_gas().expect("bounded quorum")
                }
            },
        );
        gas.initial_regular_gas +=
            key_auth_gas(
                ka_sig_gas,
                ka.num_limits,
                &ka.scope_counts,
                ka.has_witness,
                ka.is_admin,
                gas_params,
                hardfork,
            );
    }

    // 6. Per-call costs (calldata + CREATE).
    let mut total_tokens: u64 = 0;
    for call in calls {
        if !call.value.is_zero() {
            return Err(rejected("value transfer in Tempo Transaction not allowed"));
        }
        let tokens = get_tokens_in_calldata_istanbul(&call.input);
        total_tokens += tokens;

        if call.to.is_create() {
            gas.initial_regular_gas += gas_params.get(GasId::Create);
            gas.initial_regular_gas += gas_params.get(GasId::TxInitcodeCost)
                * evm2::utils::num_words(call.input.len()) as u64;
        }
    }
    gas.initial_regular_gas += total_tokens * gas_params.get(GasId::TxTokenCost);

    // 7. Access list costs (from base TxEnv).
    let (accounts, storages) = ethereum::access_list_counts(tx.access_list_or_empty());
    gas.initial_regular_gas += accounts * gas_params.get(GasId::TxAccessListAddressCost);
    gas.initial_regular_gas += storages * gas_params.get(GasId::TxAccessListStorageKeyCost);

    // 8. Floor gas (EIP-7623).
    gas.floor_gas = gas_params.tx_floor_cost_with_tokens(total_tokens, 0, 0);

    Ok(gas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::api::test_env::{
        account as loaded_account, slot as pending_slot, tempo_error, test_evm,
        test_evm_with_spec, SeededAccounts, TestCfg, TestEnv, TestTransact,
    };
    use crate::tempo::block::TempoBlockEnv;
    use crate::tempo::tx::TestTxEnv;
    use crate::tempo::precompile::{account_keychain::transient_slots, ACCOUNT_KEYCHAIN_ADDRESS};
    use crate::tempo::hardfork::TempoHardfork;
    use evm2::evm::{CacheDB, EmptyDB};
    use alloy::primitives::Address;

    /// An EVM and the transaction its handler steps run on. revm kept the
    /// transaction in the EVM context; evm2 passes it to each step.
    struct TestEvm {
        evm: TempoEvm<'static>,
        tx: TempoTxEnv,
    }

    impl std::ops::Deref for TestEvm {
        type Target = TempoEvm<'static>;
        fn deref(&self) -> &Self::Target {
            &self.evm
        }
    }

    impl std::ops::DerefMut for TestEvm {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.evm
        }
    }

    /// The test database behind `evm`.
    fn cache_db<'e>(evm: &'e mut TempoEvm<'static>) -> &'e mut CacheDB<EmptyDB> {
        let db: &mut (dyn evm2::evm::NonStaticAny + 'static) = evm.database_mut();
        let db: &mut SeededAccounts<CacheDB<EmptyDB>> =
            db.downcast_mut().expect("test EVMs use CacheDB<EmptyDB>");
        &mut db.0
    }

    /// Loads `key` of `address` and returns whether it was cold.
    fn is_cold(evm: &mut TempoEvm<'_>, address: Address, key: U256) -> bool {
        !evm.state_mut().storage_slot(&address, key).unwrap().is_warm()
    }

    fn make_evm_with_spec(spec: TempoHardfork) -> TestEvm {
        make_evm_with_spec_at(spec, 1_770_908_500) // Post-T1A
    }

    fn make_evm_with_spec_at(spec: TempoHardfork, timestamp: u64) -> TestEvm {
        let mut cfg = TestCfg::new_with_spec(spec);
        cfg.chain_id = 4217;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = alloy::primitives::U256::from(timestamp);
        block_env.gas_limit = U256::from(100_000_000);
        let env = TestEnv::new(cfg, block_env);
        // test_evm derives the runtime spec from timestamp. These unit tests
        // exercise helpers directly, so select the requested layout explicitly.
        let evm = test_evm_with_spec(env, spec, CacheDB::new(EmptyDB::default()));
        TestEvm { evm, tx: TempoTxEnv::default() }
    }

    fn make_evm() -> TestEvm {
        make_evm_with_spec(TempoHardfork::default())
    }

    fn make_cached_evm_with_spec(spec: TempoHardfork) -> TestEvm {
        make_cached_evm_with_balance_check(spec, true)
    }

    fn make_cached_evm_with_balance_check(spec: TempoHardfork, balance_check: bool) -> TestEvm {
        make_cached_evm(spec, balance_check, 1_770_908_500)
    }

    fn make_cached_evm(spec: TempoHardfork, balance_check: bool, timestamp: u64) -> TestEvm {
        let mut cfg = TestCfg::new_with_spec(spec);
        cfg.chain_id = 4217;
        cfg.disable_balance_check = !balance_check;
        cfg.disable_nonce_check = true;
        cfg.disable_eip3607 = true;
        cfg.disable_block_gas_limit = true;
        cfg.disable_base_fee = true;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = alloy::primitives::U256::from(timestamp);
        block_env.gas_limit = U256::from(100_000_000);
        let env = TestEnv::new(cfg, block_env);
        let db = CacheDB::new(EmptyDB::default());
        let evm = test_evm_with_spec(env, spec, db);
        TestEvm { evm, tx: TempoTxEnv::default() }
    }

    #[test]
    fn warm_fee_token_balance_resolves_tip20_transfer_and_warms_inferred_balance() {
        use crate::tempo::{
            precompile::{storage_types::StorageKey, DEFAULT_FEE_TOKEN},
            tx::TempoTxEnv,
        };
        use alloy::sol_types::SolCall;
        use alloy::primitives::TxKind;

        let payer = Address::repeat_byte(0x11);
        let inferred = alloy::primitives::address!("0x20c0000000000000000000000000000000000011");
        let balance_slot = payer.mapping_slot(U256::from(9));
        let mut currency = [0u8; 32];
        currency[..3].copy_from_slice(b"USD");
        currency[31] = 6;

        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        cache_db(&mut evm.evm)
            .insert_account_storage(&inferred, &U256::from(4), &U256::from_be_bytes(currency));
        cache_db(&mut evm.evm)
            .insert_account_storage(&inferred, &balance_slot, &U256::from(77));
        evm.ext_mut().resolved_fee_token = Some(DEFAULT_FEE_TOKEN);
        evm.tx = TempoTxEnv {
            ..TestTxEnv {
                caller: payer,
                kind: TxKind::Call(inferred),
                data: crate::tempo::precompile::tip20::ITIP20::transferCall {
                    to: Address::repeat_byte(0x22),
                    amount: U256::ONE,
                }
                .abi_encode()
                .into(),
                ..Default::default()
            }.into()
        };

        warm_fee_token_balance(&mut evm.evm, &evm.tx).unwrap();

        assert_eq!(evm.ext().resolved_fee_token, Some(inferred));
        assert!(!is_cold(&mut evm, inferred, balance_slot));
        let default_balance_is_cold = is_cold(&mut evm, DEFAULT_FEE_TOKEN, balance_slot);
        assert!(default_balance_is_cold);
    }

    /// TIP-1115 (T13): pathUSD pays if it covers the maximum fee, else OUSD; one
    /// token must cover all of it. With the balance check disabled the same token
    /// is chosen; when none covers the fee, tokens are read against the fee capped
    /// at the payer's allowance, as the writer RPC does for a request without gas.
    #[test]
    fn warm_fee_token_balance_uses_t13_fallback_fee_tokens() {
        use crate::tempo::{precompile::storage_types::StorageKey, tx::TempoTxEnv};
        use alloy::primitives::TxKind;

        let payer = Address::repeat_byte(0x11);
        let balance_slot = payer.mapping_slot(U256::from(9));
        let [path_usd, ousd] = *TempoHardfork::T13.fallback_fee_tokens() else {
            panic!("T13 has two fallback fee tokens");
        };
        let mut usd = [0u8; 32];
        usd[..3].copy_from_slice(b"USD");
        usd[31] = 6;

        // gas_limit * gas_price / 1e12 = 1_000_000 token units.
        let run = |path_usd_balance: u64, ousd_balance: u64, balance_check: bool| {
            let mut evm = make_cached_evm_with_balance_check(TempoHardfork::T13, balance_check);
            for (token, balance) in [(path_usd, path_usd_balance), (ousd, ousd_balance)] {
                let db = cache_db(&mut evm.evm);
                db.insert_account_storage(&token, &U256::from(4), &U256::from_be_bytes(usd));
                db.insert_account_storage(&token, &balance_slot, &U256::from(balance));
            }
            evm.tx = TempoTxEnv {
                ..TestTxEnv {
                    caller: payer,
                    kind: TxKind::Call(Address::repeat_byte(0x33)),
                    gas_limit: 1_000_000,
                    gas_price: 1_000_000_000_000,
                    ..Default::default()
                }.into()
            };
            let result = warm_fee_token_balance(&mut evm.evm, &evm.tx);
            let cold = [path_usd, ousd].map(|token| is_cold(&mut evm, token, balance_slot));
            (result.map(|()| evm.ext().resolved_fee_token), cold)
        };

        assert_eq!(run(1_000_000, 0, true), (Ok(Some(path_usd)), [false, true]));
        assert_eq!(
            run(999_999, 1_000_000, true),
            (Ok(Some(ousd)), [false, false])
        );
        let (result, cold) = run(999_999, 999_998, true);
        assert!(matches!(
            result,
            Err(HandlerError::InsufficientFunds { fee, balance })
                if fee == U256::from(1_000_000) && balance == U256::from(999_999)
        ));
        assert_eq!(cold, [false, false]);

        // With the balance check off, a fallback token must still cover the fee,
        // as in the writer: the gas limit is not lowered to fit the balance.
        assert_eq!(
            run(999_999, 1_000_000, false),
            (Ok(Some(ousd)), [false, false])
        );
        for (path_usd_balance, ousd_balance, richest) in [
            (999_998, 999_999, 999_999),
            (999_999, 0, 999_999),
            (0, 0, 0),
        ] {
            let (result, _) = run(path_usd_balance, ousd_balance, false);
            assert!(matches!(
                result,
                Err(HandlerError::InsufficientFunds { fee, balance })
                    if fee == U256::from(1_000_000) && balance == U256::from(richest)
            ));
        }
    }

    /// A 2D-nonce transaction skips the protocol nonce check without leaving
    /// `disable_nonce_check` set for later transactions on the same EVM.
    #[test]
    fn two_d_nonce_skips_nonce_check_without_mutating_cfg() {
        let mut evm = make_evm_with_spec(TempoHardfork::T11);
        assert!(evm.feature(EvmFeatures::NONCE_CHECK));
        let caller = Address::repeat_byte(0x61);
        evm.tx.caller = caller;
        evm.tx.base_mut().nonce = 5;
        evm.tx.tempo_fields = Some(TempoTxFields {
            nonce_key: U256::from(7),
            ..Default::default()
        });
        TempoHandler::validate_against_state_and_deduct_caller(&mut evm.evm, &evm.tx)
            .expect("2D nonce skips the protocol nonce check");
        assert!(evm.feature(EvmFeatures::NONCE_CHECK));

        evm.tx.tempo_fields = None;
        assert!(matches!(
            TempoHandler::validate_against_state_and_deduct_caller(&mut evm.evm, &evm.tx),
            Err(HandlerError::InvalidNonce { expected: 0, got: 5 })
        ));
    }

    /// Ported from official v1.16.0 tip20 `burn_at_bridge_caught_failure_restores_access_key_limit`:
    /// a bridge (Multicall3 with BURN_AT_ROLE) burns from the transaction origin, whose access key
    /// has a 100 limit. A successful bridged burn of 10 charges the key (control); a burn of 50 then
    /// charges the limit before failing on balance, and the caught failure must roll the charge
    /// back together with the burn.
    #[test]
    fn burn_at_bridge_caught_failure_restores_access_key_limit() {
        use crate::tempo::precompile::account_keychain::{AccountKeychain, IAccountKeychain};
        use crate::tempo::precompile::tip20::{
            IRolesAuth, TIP20Token, BURN_AT_ROLE, ISSUER_ROLE, ITIP20,
        };
        use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx, PATH_USD_ADDRESS};
        use alloy::sol_types::{SolCall, SolError, SolEvent};
        use evm2::bytecode::Bytecode;
        use evm2::evm::CacheDB;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;
        use alloy::primitives::B256;
        use evm2::AccountInfo;
        use tempo_contracts::{Multicall3, MULTICALL3_ADDRESS};

        let holder = Address::repeat_byte(0x11);
        let key = Address::repeat_byte(0x12);
        let mut cfg = TestCfg::new_with_spec(TempoHardfork::T12);
        cfg.chain_id = 4217;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = U256::from(1_791_900_000u64 + 100); // mainnet T12
        block_env.gas_limit = U256::from(100_000_000);
        let mut evm = test_evm(TestEnv::new(cfg, block_env), CacheDB::new(EmptyDB::default()));
        assert_eq!(evm.config_spec_id(), TempoHardfork::T12);

        let with_storage = |evm: &mut TempoEvm<'_>,
                            f: &mut dyn FnMut() -> crate::tempo::precompile::Result<()>| {
            let mut storage = LeafageStorageProvider::new_max_gas(evm, TempoHardfork::T12);
            StorageCtx::enter(&mut storage, || f()).unwrap();
        };
        with_storage(&mut evm, &mut || {
            let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            token.initialize(Address::ZERO, "Path USD", "pathUSD", "USD", PATH_USD_ADDRESS, holder)?;
            for (role, account) in [(*ISSUER_ROLE, holder), (*BURN_AT_ROLE, MULTICALL3_ADDRESS)] {
                token.grant_role(holder, IRolesAuth::grantRoleCall { role, account })?;
            }
            token.mint(holder, ITIP20::mintCall { to: holder, amount: U256::from(40) })?;
            let mut keychain = AccountKeychain::new();
            keychain.initialize()?;
            keychain.set_tx_origin(holder)?;
            keychain.authorize_key_with_restrictions(
                holder,
                key,
                IAccountKeychain::SignatureType::Secp256k1,
                IAccountKeychain::KeyRestrictions {
                    expiry: u64::MAX,
                    enforceLimits: true,
                    limits: vec![IAccountKeychain::TokenLimit {
                        token: PATH_USD_ADDRESS,
                        amount: U256::from(100),
                        period: 0,
                    }],
                    allowAnyCalls: true,
                    allowedCalls: vec![],
                },
                None,
            )
        });
        evm.state_mut().commit_transaction();
        evm.state_mut().clear_transaction_state();
        let code = Bytecode::new_raw(Multicall3::DEPLOYED_BYTECODE.clone());
        cache_db(&mut evm).insert_account_info(
            &MULTICALL3_ADDRESS,
            AccountInfo {
                code_hash: code.hash_slow(),
                code: Some(code),
                ..Default::default()
            },
        );

        // The holder signs with the access key; Multicall3 calls burnAt(holder, amount).
        let bridge_burn = |amount: u64, allow_failure: bool, nonce: u64| {
            let data: Bytes = Multicall3::aggregate3Call {
                calls: vec![Multicall3::Call3 {
                    target: PATH_USD_ADDRESS,
                    allowFailure: allow_failure,
                    callData: ITIP20::burnAtCall { from: holder, amount: U256::from(amount) }
                        .abi_encode()
                        .into(),
                }],
            }
            .abi_encode()
            .into();
            TempoTxEnv {
                tempo_fields: Some(TempoTxFields {
                    aa_calls: vec![TempoCall {
                        to: TxKind::Call(MULTICALL3_ADDRESS),
                        value: U256::ZERO,
                        input: data.clone(),
                    }],
                    is_keychain: true,
                    key_id: Some(key),
                    sig_type: TempoSigType::Secp256k1,
                    ..Default::default()
                }),
                tx_hash: B256::ZERO,
                stateful_simulation_replay_id: None,
                unique_tx_identifier: None,
                gas_estimation: false,
                pending_sponsor: None,
                ..TestTxEnv {
                    caller: holder,
                    gas_limit: 1_000_000,
                    kind: TxKind::Call(MULTICALL3_ADDRESS),
                    data: data.clone(),
                    nonce,
                    chain_id: Some(4217),
                    ..Default::default()
                }
                .into()
            }
        };
        let spend_logs = |result: &evm2::TxResult<TempoEvmTypes>| {
            result
                .logs
                .iter()
                .filter_map(|log| IAccountKeychain::AccessKeySpend::decode_log(log).ok())
                .filter(|log| log.data.token == PATH_USD_ADDRESS)
                .count()
        };

        // Control: a successful bridged burn charges the holder's access key.
        let charged = evm.transact_commit(bridge_burn(10, false, 0)).unwrap();
        assert!(charged.is_success(), "{charged:?}");
        assert_eq!(spend_logs(&charged), 1);

        let result = evm.transact_commit(bridge_burn(50, true, 1)).unwrap();
        assert!(result.is_success(), "{result:?}");
        let calls =
            Multicall3::aggregate3Call::abi_decode_returns(&result.output).unwrap();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].success);
        assert_eq!(
            calls[0].returnData.as_ref(),
            ITIP20::InsufficientBalance {
                available: U256::from(30),
                required: U256::from(50),
                token: PATH_USD_ADDRESS,
            }
            .abi_encode()
        );
        assert!(result.logs.iter().all(|log| log.address != PATH_USD_ADDRESS));
        assert_eq!(spend_logs(&result), 0);

        with_storage(&mut evm, &mut || {
            let token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
            assert_eq!(
                token.balance_of(ITIP20::balanceOfCall { account: holder })?,
                U256::from(30)
            );
            assert_eq!(token.total_supply()?, U256::from(30));
            assert_eq!(
                AccountKeychain::new().get_remaining_limit(
                    IAccountKeychain::getRemainingLimitCall {
                        account: holder,
                        keyId: key,
                        token: PATH_USD_ADDRESS,
                    }
                )?,
                U256::from(90)
            );
            Ok(())
        });
    }

    fn expiring_nonce_tx(valid_before: u64, replay_hash: alloy::primitives::B256) -> TempoTxEnv {
        use crate::tempo::tx::{TempoCall, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: vec![TempoCall {
                    to: TxKind::Call(Address::with_last_byte(0x92)),
                    value: U256::ZERO,
                    input: Bytes::new(),
                }],
                nonce_key: U256::MAX,
                valid_before: Some(valid_before),
                ..Default::default()
            }),
            tx_hash: replay_hash,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: Some(replay_hash),
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::with_last_byte(0x91),
                gas_limit: 10_000_000,
                nonce: 0,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        }
    }

    fn p256_address(signing_key: &p256::ecdsa::SigningKey) -> Address {
        let encoded = signing_key.verifying_key().to_encoded_point(false);
        let x = encoded.x().expect("P256 public key has x");
        let y = encoded.y().expect("P256 public key has y");
        let hash = alloy::primitives::keccak256([x.as_slice(), y.as_slice()].concat());
        Address::from_slice(&hash[12..])
    }

    fn sign_key_authorization(
        authorization: crate::tempo::fee_payer::KeyAuthorization,
        signing_key: &p256::ecdsa::SigningKey,
    ) -> crate::tempo::fee_payer::SignedKeyAuthorization {
        use crate::tempo::fee_payer::{P256SignatureWithPreHash, PrimitiveSignature};
        use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature as P256Signature};

        let hash = authorization.signature_hash();
        let signature: P256Signature = signing_key
            .sign_prehash(hash.as_slice())
            .expect("P256 prehash signature");
        let signature = signature.normalize_s().unwrap_or(signature);
        let encoded = signing_key.verifying_key().to_encoded_point(false);
        crate::tempo::fee_payer::SignedKeyAuthorization {
            authorization,
            signature: PrimitiveSignature::P256(P256SignatureWithPreHash {
                r: alloy::primitives::B256::from_slice(&signature.r().to_bytes()),
                s: alloy::primitives::B256::from_slice(&signature.s().to_bytes()),
                pub_key_x: alloy::primitives::B256::from_slice(
                    encoded.x().expect("P256 public key has x"),
                ),
                pub_key_y: alloy::primitives::B256::from_slice(
                    encoded.y().expect("P256 public key has y"),
                ),
                pre_hash: false,
            })
            .into(),
        }
    }

    fn key_status(
        evm: &mut TempoEvm<'_>,
        account: Address,
        key_id: Address,
    ) -> (bool, bool) {
        use crate::tempo::precompile::account_keychain::AccountKeychain;
        use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx};

        let spec = evm.config_spec_id();
        let mut storage = LeafageStorageProvider::new_max_gas(evm, spec);
        StorageCtx::enter(&mut storage, || {
            let keychain = AccountKeychain::new();
            (
                keychain.is_active_key(account, key_id).unwrap(),
                keychain.is_admin_key(account, key_id).unwrap(),
            )
        })
    }

    #[test]
    fn review_high_s_key_authorization_does_not_mutate_keychain() {
        use crate::tempo::fee_payer::{
            KeyAuthorization, PrimitiveSignature, SignatureType, SignedKeyAuthorization,
        };
        use crate::tempo::tx::TempoKeyAuthGas;
        use alloy::primitives::Signature;
        let key = Address::repeat_byte(0x42);
        let authorization = KeyAuthorization {
            chain_id: 4217,
            key_type: SignatureType::Secp256k1,
            key_id: key,
            expiry: None,
            limits: None,
            allowed_calls: None,
            witness: None,
            is_admin: false,
            account: None,
        };
        let low = Signature::new(U256::ONE, U256::ONE, false);
        let root = PrimitiveSignature::Secp256k1(low)
            .recover_signer(&authorization.signature_hash())
            .unwrap();
        let high_s: U256 = "0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364140"
            .parse()
            .unwrap();
        for high in [true, false] {
            let mut evm = make_evm_with_spec_at(TempoHardfork::T6, 1_782_223_200);
            evm.tx.caller = root;
            set_keychain_tx_origin(&mut evm.evm, &evm.tx);
            evm.tx.tempo_fields = Some(TempoTxFields {
                key_auth: Some(TempoKeyAuthGas {
                    signed_authorization: Some(SignedKeyAuthorization {
                        authorization: authorization.clone(),
                        signature: PrimitiveSignature::Secp256k1(if high {
                            Signature::new(U256::ONE, high_s, true)
                        } else {
                            low
                        })
                        .into(),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let result = apply_signed_key_authorization(&mut evm.evm, &evm.tx, None);
            if high {
                assert!(matches!(
            result.as_ref().map_err(tempo_error),
            Err(Some(
                        TempoInvalidTransaction::KeyAuthorizationSignatureRecoveryFailed
                    ))
                ));
                assert_eq!(key_status(&mut evm, root, key), (false, false));
            } else {
                result.unwrap();
                assert_eq!(key_status(&mut evm, root, key), (true, false));
            }
        }
    }

    #[test]
    fn t6_rpc_signed_key_authorization_mutates_keychain_state() {
        use crate::tempo::fee_payer::{KeyAuthorization, SignatureType};
        use crate::tempo::tx::TempoKeyAuthGas;
        use p256::ecdsa::SigningKey;
        use p256::elliptic_curve::rand_core::OsRng;

        let root_key = SigningKey::random(&mut OsRng);
        let root = p256_address(&root_key);
        let admin_key = SigningKey::random(&mut OsRng);
        let admin = p256_address(&admin_key);
        let child = Address::repeat_byte(0x42);

        let mut evm = make_evm_with_spec_at(TempoHardfork::T6, 1_782_223_200);
        evm.tx.caller = root;
        set_keychain_tx_origin(&mut evm.evm, &evm.tx);

        let admin_authorization = sign_key_authorization(
            KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::P256,
                key_id: admin,
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: true,
                account: Some(root),
            },
            &root_key,
        );
        evm.tx.tempo_fields = Some(TempoTxFields {
            sig_type: TempoSigType::P256,
            key_auth: Some(TempoKeyAuthGas {
                sig_type: TempoSigType::P256,
                is_admin: true,
                signed_authorization: Some(admin_authorization),
                ..Default::default()
            }),
            ..Default::default()
        });
        apply_signed_key_authorization(&mut evm.evm, &evm.tx, None).expect("root authorizes admin");
        assert_eq!(key_status(&mut evm, root, admin), (true, true));

        let child_authorization = sign_key_authorization(
            KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::Secp256k1,
                key_id: child,
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: false,
                account: Some(root),
            },
            &admin_key,
        );
        evm.tx.tempo_fields = Some(TempoTxFields {
            sig_type: TempoSigType::P256,
            is_keychain: true,
            key_id: Some(admin),
            key_auth: Some(TempoKeyAuthGas {
                sig_type: TempoSigType::P256,
                signed_authorization: Some(child_authorization),
                ..Default::default()
            }),
            ..Default::default()
        });
        validate_existing_keychain_transaction(&mut evm.evm, &evm.tx)
            .expect("existing admin transaction key validates");
        apply_signed_key_authorization(&mut evm.evm, &evm.tx, None)
            .expect("admin authorizes child");
        assert_eq!(key_status(&mut evm, root, child), (true, false));
    }

    /// Like the writer, a new non-admin authorization fails with `KeyAlreadyExists`
    /// when call-scope rows of the key are left in storage.
    #[test]
    fn inline_authorization_rejects_stale_call_scopes() {
        use crate::tempo::fee_payer::{KeyAuthorization, SignatureType};
        use crate::tempo::precompile::account_keychain::AccountKeychain;
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::ACCOUNT_KEYCHAIN_ADDRESS;
        use crate::tempo::tx::TempoKeyAuthGas;
        use p256::ecdsa::SigningKey;
        use p256::elliptic_curve::rand_core::OsRng;

        let root_key = SigningKey::random(&mut OsRng);
        let root = p256_address(&root_key);
        let child = Address::repeat_byte(0x43);
        let authorization = sign_key_authorization(
            KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::Secp256k1,
                key_id: child,
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: false,
                account: Some(root),
            },
            &root_key,
        );
        for stale in [false, true] {
            let mut evm = make_evm_with_spec_at(TempoHardfork::T6, 1_782_223_200);
            evm.tx.caller = root;
            set_keychain_tx_origin(&mut evm.evm, &evm.tx);
            if stale {
                // One target left in the key's scope tree.
                let key_hash = AccountKeychain::spending_limit_key(root, child);
                let targets_len =
                    key_hash.mapping_slot(AccountKeychain::new().call_scope_base) + U256::ONE;
                cache_db(&mut evm.evm).insert_account_storage(
                    &ACCOUNT_KEYCHAIN_ADDRESS,
                    &targets_len,
                    &U256::ONE,
                );
            }
            evm.tx.tempo_fields = Some(TempoTxFields {
                sig_type: TempoSigType::P256,
                key_auth: Some(TempoKeyAuthGas {
                    sig_type: TempoSigType::P256,
                    signed_authorization: Some(authorization.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let result = apply_signed_key_authorization(&mut evm.evm, &evm.tx, None);
            assert_eq!(result.is_err(), stale, "{result:?}");
            assert_eq!(key_status(&mut evm, root, child), (!stale, false));
        }
    }

    #[test]
    fn t1_key_authorization_adds_actual_precompile_gas() {
        use crate::tempo::fee_payer::{KeyAuthorization, SignatureType};
        use crate::tempo::tx::TempoKeyAuthGas;
        use p256::ecdsa::SigningKey;
        use p256::elliptic_curve::rand_core::OsRng;

        let root_key = SigningKey::random(&mut OsRng);
        let root = p256_address(&root_key);
        let child = Address::repeat_byte(0x43);
        let signed = sign_key_authorization(
            KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::Secp256k1,
                key_id: child,
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: false,
                account: None,
            },
            &root_key,
        );

        for spec in [TempoHardfork::T1, TempoHardfork::T1A] {
            let mut evm = make_evm_with_spec(spec);
            evm.tx.caller = root;
            evm.tx.base_mut().gas_limit = 10_000_000;
            evm.tx.tempo_fields = Some(TempoTxFields {
                key_auth: Some(TempoKeyAuthGas {
                    signed_authorization: Some(signed.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });

            let initial = 100_000;
            let mut init_gas = InitialAndFloorGas { initial_regular_gas: initial, floor_gas: 0 };
            apply_signed_key_authorization(&mut evm.evm, &evm.tx, Some(&mut init_gas)).unwrap();
            // Pre-T4 AuthorizedKey store includes the packed-group SLOAD.
            assert_eq!(init_gas.initial_regular_gas - initial, 250_675);
            assert_eq!(key_status(&mut evm, root, child), (true, false));
        }
    }

    #[test]
    fn t1_key_authorization_out_of_gas_reverts_only_authorization() {
        use crate::tempo::fee_payer::{KeyAuthorization, SignatureType};
        use crate::tempo::tx::TempoKeyAuthGas;
        use p256::ecdsa::SigningKey;
        use p256::elliptic_curve::rand_core::OsRng;

        let root_key = SigningKey::random(&mut OsRng);
        let root = p256_address(&root_key);
        let child = Address::repeat_byte(0x44);
        let signed = sign_key_authorization(
            KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::Secp256k1,
                key_id: child,
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: false,
                account: None,
            },
            &root_key,
        );

        let mut evm = make_evm_with_spec(TempoHardfork::T1A);
        evm.tx.caller = root;
        evm.tx.base_mut().gas_limit = 100_001;
        evm.tx.tempo_fields = Some(TempoTxFields {
            key_auth: Some(TempoKeyAuthGas {
                signed_authorization: Some(signed),
                ..Default::default()
            }),
            ..Default::default()
        });

        let mut init_gas = InitialAndFloorGas { initial_regular_gas: 100_000, floor_gas: 0 };
        apply_signed_key_authorization(&mut evm.evm, &evm.tx, Some(&mut init_gas)).unwrap();
        assert_eq!(init_gas.initial_regular_gas, u64::MAX);
        assert_eq!(key_status(&mut evm, root, child), (false, false));
    }

    /// Writer halts a T1/T1A transaction whose metered key authorization runs
    /// out of gas: all gas is consumed and no call executes, so a CREATE does
    /// not bump the protocol nonce (handler.rs oog_frame_result_if_intrinsic_exceeds_limit).
    #[test]
    fn t1_key_authorization_out_of_gas_halts_without_executing_calls() {
        use crate::tempo::fee_payer::{KeyAuthorization, SignatureType};
        use crate::tempo::tx::{TempoCall, TempoKeyAuthGas};
        use p256::ecdsa::SigningKey;
        use p256::elliptic_curve::rand_core::OsRng;
        use alloy::primitives::TxKind;

        let root_key = SigningKey::random(&mut OsRng);
        let root = p256_address(&root_key);
        let signed = sign_key_authorization(
            KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::Secp256k1,
                key_id: Address::repeat_byte(0x45),
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: false,
                account: None,
            },
            &root_key,
        );

        // Both limits cover intrinsic gas but not the ~250k authorization write.
        for (to, gas_limit) in [
            (TxKind::Call(Address::with_last_byte(0x99)), 100_000),
            (TxKind::Create, 700_000),
        ] {
            let mut tx = TempoTxEnv::default();
            tx.caller = root;
            tx.base_mut().kind = to;
            tx.base_mut().nonce = 1;
            tx.base_mut().gas_limit = gas_limit;
            tx.base_mut().chain_id = Some(4217);
            tx.tempo_fields = Some(TempoTxFields {
                aa_calls: vec![TempoCall {
                    to,
                    ..Default::default()
                }],
                key_auth: Some(TempoKeyAuthGas {
                    sig_type: TempoSigType::P256,
                    signed_authorization: Some(signed.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            });
            let mut evm = make_cached_evm_with_spec(TempoHardfork::T1A);
            let result = evm.transact_detached(tx).unwrap();
            assert!(
                matches!(
                    result.result,
                    evm2::TxResultExt { stop: InstrStop::OutOfGas, .. }
                ),
                "{to:?}: {:?}",
                result.result
            );
            assert_eq!(result.result.tx_gas_used(), gas_limit, "{to:?}");
            // CALL bumps the protocol nonce before execution; CREATE never
            // reaches frame creation.
            let expected_nonce = if to.is_call() { 1 } else { 0 };
            assert_eq!(
                loaded_account(&result.pending_state, root).nonce,
                expected_nonce,
                "{to:?}"
            );
        }
    }

    #[test]
    fn test_set_keychain_tx_origin_writes_caller_to_transient_storage() {
        let caller = Address::with_last_byte(0xAA);
        let mut evm = make_evm();
        evm.tx.caller = caller;

        let (_, tx_origin_slot) = transient_slots(TempoHardfork::default());
        // Before: the fork-dependent slot should be zero (transient storage default)
        let before = evm.state_mut().tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(tx_origin_slot));
        assert_eq!(before, U256::ZERO, "tx_origin should be zero before set");

        // Act
        set_keychain_tx_origin(&mut evm.evm, &evm.tx);

        // After: the fork-dependent slot should contain the caller address
        let after = evm.state_mut().tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(tx_origin_slot));
        let expected: U256 = caller.into_word().into();
        assert_eq!(after, expected, "tx_origin should equal caller after set");
    }

    #[test]
    fn test_set_keychain_tx_origin_zero_caller() {
        let mut evm = make_evm();
        let (_, tx_origin_slot) = transient_slots(TempoHardfork::default());
        // caller defaults to Address::ZERO
        assert_eq!(evm.tx.caller, Address::ZERO);

        set_keychain_tx_origin(&mut evm.evm, &evm.tx);

        // tstore with zero value removes the entry, tload returns zero
        let after = evm.state_mut().tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(tx_origin_slot));
        assert_eq!(after, U256::ZERO, "zero caller should result in zero tx_origin");
    }

    #[test]
    fn test_set_channel_open_context_hash_writes_to_transient_slot_3() {
        use crate::tempo::precompile::TIP20_CHANNEL_RESERVE_ADDRESS;
        use crate::tempo::tx::RPC_SIMULATION_UNIQUE_TX_IDENTIFIER;

        let mut evm = make_evm();
        evm.tx.unique_tx_identifier = Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER);
        set_channel_open_context_hash(&mut evm.evm, &evm.tx);

        let actual = evm.state_mut().tload(&TIP20_CHANNEL_RESERVE_ADDRESS, &U256::from(3));
        assert_eq!(
            actual,
            U256::from_be_bytes(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER.0),
        );
    }

    #[test]
    fn stateful_simulation_preserves_mpp_sentinel() {
        use crate::tempo::precompile::TIP20_CHANNEL_RESERVE_ADDRESS;
        use crate::tempo::tx::RPC_SIMULATION_UNIQUE_TX_IDENTIFIER;
        use alloy::primitives::B256;

        for index in [0, 7] {
            let mut evm = make_evm();
            evm.tx.unique_tx_identifier = Some(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER);
            evm.tx
                .set_stateful_simulation_context(B256::repeat_byte(0x71), index);
            set_channel_open_context_hash(&mut evm.evm, &evm.tx);
            assert_eq!(
                evm.state_mut().tload(&TIP20_CHANNEL_RESERVE_ADDRESS, &U256::from(3)),
                U256::from_be_bytes(RPC_SIMULATION_UNIQUE_TX_IDENTIFIER.0),
                "stateful entry {index} must preserve the RPC MPP context",
            );
        }
    }

    #[test]
    fn stateful_mpp_open_topup_close_uses_rpc_descriptor() {
        use crate::tempo::precompile::{
            tip20::{IRolesAuth, TIP20Token, ISSUER_ROLE, ITIP20},
            tip20_channel_reserve::ITIP20ChannelReserve as Mpp,
            LeafageStorageProvider, StorageCtx, PATH_USD_ADDRESS, TIP20_CHANNEL_RESERVE_ADDRESS,
        };
        use crate::tempo::tx::{TempoCall, RPC_SIMULATION_UNIQUE_TX_IDENTIFIER as CONTEXT};
        use alloy::primitives::{aliases::U96, keccak256, Bytes, TxKind, B256};
        use alloy::sol_types::{SolCall, SolError, SolValue};

        let payer = Address::repeat_byte(0x11);
        let salt = B256::repeat_byte(0x44);
        let descriptor = Mpp::ChannelDescriptor {
            payer,
            payee: payer,
            operator: Address::ZERO,
            token: PATH_USD_ADDRESS,
            salt,
            authorizedSigner: Address::ZERO,
            expiringNonceHash: CONTEXT,
        };
        let channel_id = keccak256(
            (
                payer,
                payer,
                Address::ZERO,
                PATH_USD_ADDRESS,
                salt,
                Address::ZERO,
                CONTEXT,
                TIP20_CHANNEL_RESERVE_ADDRESS,
                U256::from(4217),
            )
                .abi_encode(),
        );
        let open = Mpp::openCall {
            payee: payer,
            operator: Address::ZERO,
            token: PATH_USD_ADDRESS,
            deposit: U96::from(100),
            salt,
            authorizedSigner: Address::ZERO,
        }
        .abi_encode();
        let topup = Mpp::topUpCall {
            descriptor: descriptor.clone(),
            additionalDeposit: U96::from(20),
        }
        .abi_encode();

        for spec in [TempoHardfork::T5, TempoHardfork::T10, TempoHardfork::T11] {
            for aa in [false, true] {
                // Registration captures the fork at construction; changing
                // cfg.spec afterwards does not install the T5 MPP precompile.
                let mut evm = make_cached_evm(
                    spec,
                    true,
                    spec.as_official().mainnet_activation_timestamp().unwrap(),
                )
                .evm;
                {
                    let mut storage = LeafageStorageProvider::new_max_gas(&mut evm, spec);
                    StorageCtx::enter(&mut storage, || {
                        let mut token = TIP20Token::from_address_unchecked(PATH_USD_ADDRESS);
                        token.initialize(
                            Address::ZERO,
                            "Path USD",
                            "pathUSD",
                            "USD",
                            PATH_USD_ADDRESS,
                            payer,
                        )?;
                        token.grant_role(
                            payer,
                            IRolesAuth::grantRoleCall {
                                role: *ISSUER_ROLE,
                                account: payer,
                            },
                        )?;
                        token.mint(
                            payer,
                            ITIP20::mintCall {
                                to: payer,
                                amount: U256::from(1000),
                            },
                        )
                    })
                    .unwrap();
                }
                evm.state_mut().commit_transaction();
                evm.state_mut().clear_transaction_state();
                let make_tx = |input: Vec<u8>, index: u64| {
                    let mut tx = TempoTxEnv::default();
                    tx.caller = payer;
                    tx.base_mut().kind = TxKind::Call(TIP20_CHANNEL_RESERVE_ADDRESS);
                    tx.base_mut().gas_limit = 10_000_000;
                    tx.base_mut().chain_id = Some(4217);
                    tx.base_mut().data = input.clone().into();
                    tx.unique_tx_identifier = Some(CONTEXT);
                    if aa {
                        tx.tempo_fields = Some(TempoTxFields {
                            aa_calls: vec![TempoCall {
                                to: tx.kind(),
                                input: input.into(),
                                value: U256::ZERO,
                            }],
                            ..Default::default()
                        });
                    }
                    tx.set_stateful_simulation_context(B256::repeat_byte(0x71), index);
                    tx
                };
                let mut first = make_tx(open.clone(), 7);
                if aa {
                    first
                        .tempo_fields
                        .as_mut()
                        .unwrap()
                        .aa_calls
                        .push(TempoCall {
                            to: TxKind::Call(TIP20_CHANNEL_RESERVE_ADDRESS),
                            input: topup.clone().into(),
                            value: U256::ZERO,
                        });
                }
                let result = evm.transact_commit(first).unwrap();
                assert!(result.is_success(), "{spec:?}, aa={aa}: {result:?}");
                assert!(result
                    .logs
                    .iter()
                    .any(|log| log.address == TIP20_CHANNEL_RESERVE_ADDRESS
                        && log.topics().get(1) == Some(&channel_id)));
                if !aa {
                    assert!(evm
                        .transact_commit(make_tx(topup.clone(), 8))
                        .unwrap()
                        .is_success());
                }
                let read = Mpp::getChannelStateCall {
                    channelId: channel_id,
                }
                .abi_encode();
                let result = evm.transact_detached(make_tx(read, 9)).unwrap().result;
                assert_eq!(
                    result.output.as_ref(),
                    (U256::ZERO, U256::from(120), U256::ZERO).abi_encode()
                );

                let close = Mpp::closeCall {
                    descriptor: descriptor.clone(),
                    cumulativeAmount: U96::ZERO,
                    captureAmount: U96::ZERO,
                    signature: Bytes::new(),
                }
                .abi_encode();
                assert!(evm
                    .transact_commit(make_tx(close, 10))
                    .unwrap()
                    .is_success());
                // A new transaction clears opened_this_tx; fixed RPC context
                // reuses the simulation ID after close. It is not a chain ID.
                let reopened = evm.transact_commit(make_tx(open.clone(), 11)).unwrap();
                assert!(reopened.is_success(), "{reopened:?}");
                assert!(reopened
                    .logs
                    .iter()
                    .any(|log| log.address == TIP20_CHANNEL_RESERVE_ADDRESS
                        && log.topics().get(1) == Some(&channel_id)));
                let duplicate = evm.transact_commit(make_tx(open.clone(), 12)).unwrap();
                assert!(!duplicate.is_success());
                assert_eq!(
                    duplicate.output.as_ref(),
                    Mpp::ChannelAlreadyExists {}.abi_encode()
                );
            }
        }
    }

    #[test]
    fn dex_paused_output_reverts_fills_and_aa_prior_writes() {
        use crate::tempo::precompile::{
            stablecoin_dex::{IStablecoinDEX as Dex, StablecoinDEX},
            tip20::{IRolesAuth, TIP20Token, ISSUER_ROLE, ITIP20, PAUSE_ROLE},
            LeafageStorageProvider, StorageCtx, PATH_USD_ADDRESS, STABLECOIN_DEX_ADDRESS,
        };
        use crate::tempo::tx::TempoCall;
        use alloy::primitives::{address, TxKind};
        use alloy::sol_types::{SolCall, SolError};

        let maker = Address::repeat_byte(0x11);
        let taker = Address::repeat_byte(0x22);
        let base = address!("0x20c00000000000000000000000000000000000a1");
        let amount = 100_000_000u128;
        for spec in [TempoHardfork::T4, TempoHardfork::T5, TempoHardfork::T11] {
            let mut evm = make_cached_evm(
                spec,
                true,
                spec.as_official().mainnet_activation_timestamp().unwrap(),
            )
            .evm;
            {
                let mut storage = LeafageStorageProvider::new_max_gas(&mut evm, spec);
                StorageCtx::enter(&mut storage, || {
                    for (address, owner) in [(PATH_USD_ADDRESS, taker), (base, maker)] {
                        let mut token = TIP20Token::from_address_unchecked(address);
                        token.initialize(
                            Address::ZERO,
                            "USD",
                            "USD",
                            "USD",
                            PATH_USD_ADDRESS,
                            maker,
                        )?;
                        for role in [*ISSUER_ROLE, *PAUSE_ROLE] {
                            token.grant_role(
                                maker,
                                IRolesAuth::grantRoleCall {
                                    role,
                                    account: maker,
                                },
                            )?;
                        }
                        token.mint(
                            maker,
                            ITIP20::mintCall {
                                to: owner,
                                amount: U256::from(amount * 4),
                            },
                        )?;
                        token.approve(
                            owner,
                            ITIP20::approveCall {
                                spender: STABLECOIN_DEX_ADDRESS,
                                amount: U256::MAX,
                            },
                        )?;
                    }
                    let mut dex = StablecoinDEX::new();
                    dex.initialize()?;
                    dex.create_pair(base)?;
                    Ok::<_, crate::tempo::precompile::TempoPrecompileError>(())
                })
                .unwrap();
            }
            evm.state_mut().commit_transaction();
            evm.state_mut().clear_transaction_state();
            let make_tx = |caller, to, input: Vec<u8>| {
                let mut tx = TempoTxEnv::default();
                tx.caller = caller;
                tx.base_mut().kind = TxKind::Call(to);
                tx.base_mut().data = input.into();
                tx.base_mut().gas_limit = 10_000_000;
                tx.base_mut().chain_id = Some(4217);
                tx
            };
            let snapshot = |evm: &TempoEvm<'_>| {
                [PATH_USD_ADDRESS, base, STABLECOIN_DEX_ADDRESS]
                    .into_iter()
                    .flat_map(|address| {
                        evm.overlay_db().cache.storage[&address]
                            .slots
                            .iter()
                            .filter(|(_, value)| !value.is_zero())
                            .map(move |(slot, value)| ((address, *slot), *value))
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let place = Dex::placeCall {
                token: base,
                amount: amount * 2,
                isBid: false,
                tick: 0,
            }
            .abi_encode();
            assert!(evm
                .transact_commit(make_tx(maker, STABLECOIN_DEX_ADDRESS, place.clone()))
                .unwrap()
                .is_success());

            // The first AA call cancels into internal balance. Pausing then
            // placing must reject and undo cancellation, pause, and all logs.
            let before = snapshot(&evm);
            let mut aa = make_tx(maker, STABLECOIN_DEX_ADDRESS, Vec::new());
            aa.tempo_fields = Some(TempoTxFields {
                aa_calls: vec![
                    TempoCall {
                        to: TxKind::Call(STABLECOIN_DEX_ADDRESS),
                        input: Dex::cancelCall { orderId: 1 }.abi_encode().into(),
                        value: U256::ZERO,
                    },
                    TempoCall {
                        to: TxKind::Call(base),
                        input: ITIP20::pauseCall {}.abi_encode().into(),
                        value: U256::ZERO,
                    },
                    TempoCall {
                        to: TxKind::Call(STABLECOIN_DEX_ADDRESS),
                        input: place.into(),
                        value: U256::ZERO,
                    },
                ],
                ..Default::default()
            });
            let rejected = evm.transact_commit(aa).unwrap();
            assert!(!rejected.is_success(), "{spec:?}");
            assert_eq!(
                rejected.output.as_ref(),
                ITIP20::ContractPaused {}.abi_encode()
            );
            assert!(rejected.logs.is_empty());
            assert_eq!(snapshot(&evm), before, "AA rollback {spec:?}");

            assert!(evm
                .transact_commit(make_tx(maker, base, ITIP20::pauseCall {}.abi_encode()))
                .unwrap()
                .is_success());
            let before = snapshot(&evm);
            for input in [
                Dex::swapExactAmountInCall {
                    tokenIn: PATH_USD_ADDRESS,
                    tokenOut: base,
                    amountIn: amount,
                    minAmountOut: 0,
                }
                .abi_encode(),
                Dex::swapExactAmountOutCall {
                    tokenIn: PATH_USD_ADDRESS,
                    tokenOut: base,
                    amountOut: amount,
                    maxAmountIn: amount * 2,
                }
                .abi_encode(),
            ] {
                let rejected = evm
                    .transact_commit(make_tx(taker, STABLECOIN_DEX_ADDRESS, input))
                    .unwrap();
                assert!(!rejected.is_success(), "{spec:?}");
                assert_eq!(
                    rejected.output.as_ref(),
                    ITIP20::ContractPaused {}.abi_encode()
                );
                assert!(rejected.logs.is_empty());
                assert_eq!(snapshot(&evm), before, "fill rollback {spec:?}");
            }
        }
    }

    #[test]
    fn test_set_channel_open_context_hash_skips_missing_identifier() {
        use crate::tempo::precompile::TIP20_CHANNEL_RESERVE_ADDRESS;

        let mut evm = make_evm();
        set_channel_open_context_hash(&mut evm.evm, &evm.tx);
        assert_eq!(
            evm.state_mut().tload(&TIP20_CHANNEL_RESERVE_ADDRESS, &U256::from(3)),
            U256::ZERO,
        );
    }

    // ==================== set_transaction_key tests ====================

    #[test]
    fn test_set_keychain_transaction_key_writes_to_active_slot() {
        let key_id = Address::with_last_byte(0xBB);
        let mut evm = make_evm();
        let (transaction_key_slot, _) = transient_slots(TempoHardfork::default());

        let before = evm
            .state_mut()
            .tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(transaction_key_slot));
        assert_eq!(before, U256::ZERO, "transaction_key should be zero before set");

        set_keychain_transaction_key(&mut evm.evm, key_id);

        let after = evm
            .state_mut()
            .tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(transaction_key_slot));
        let expected: U256 = key_id.into_word().into();
        assert_eq!(after, expected, "transaction_key should equal key_id after set");
    }

    #[test]
    fn existing_keychain_transaction_validates_key_before_setting_transient_key() {
        use crate::tempo::precompile::account_keychain::{AccountKeychain, AuthorizedKey};
        use crate::tempo::precompile::storage_types::Handler as _;
        use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx};

        let caller = Address::repeat_byte(0xc1);
        let key_id = Address::repeat_byte(0xc2);
        let timestamp = 100u64;
        let cases = [
            ("missing", None, false),
            (
                "revoked",
                Some(AuthorizedKey {
                    expiry: u64::MAX,
                    is_revoked: true,
                    ..Default::default()
                }),
                false,
            ),
            (
                "expired",
                Some(AuthorizedKey {
                    expiry: timestamp,
                    ..Default::default()
                }),
                false,
            ),
            (
                "signature type mismatch",
                Some(AuthorizedKey {
                    signature_type: 1,
                    expiry: u64::MAX,
                    ..Default::default()
                }),
                false,
            ),
            (
                "active",
                Some(AuthorizedKey {
                    expiry: u64::MAX,
                    ..Default::default()
                }),
                true,
            ),
        ];

        for (name, key, should_accept) in cases {
            let mut evm = make_cached_evm(TempoHardfork::T6, true, timestamp);
            evm.tx.caller = caller;
            evm.tx.tempo_fields = Some(TempoTxFields {
                is_keychain: true,
                key_id: Some(key_id),
                sig_type: TempoSigType::Secp256k1,
                ..Default::default()
            });

            if let Some(key) = key {
                let mut storage =
                    LeafageStorageProvider::new_max_gas(&mut evm.evm, TempoHardfork::T6);
                StorageCtx::enter(&mut storage, || {
                    let mut keychain = AccountKeychain::new();
                    keychain.keys[caller][key_id].write(key)
                })
                .unwrap();
                drop(storage);
            }

            let result = validate_existing_keychain_transaction(&mut evm.evm, &evm.tx);
            assert_eq!(result.is_ok(), should_accept, "{name}: {result:?}");

            let (transaction_key_slot, _) = transient_slots(TempoHardfork::T6);
            let transaction_key = evm
                .state_mut()
                .tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(transaction_key_slot));
            assert_eq!(
                transaction_key,
                if should_accept {
                    U256::from_be_bytes(key_id.into_word().0)
                } else {
                    U256::ZERO
                },
                "{name}",
            );
        }
    }

    #[test]
    fn batch_prevalidation_enforces_call_scope_and_charges_storage_gas() {
        use crate::tempo::precompile::account_keychain::{
            AccountKeychain, IAccountKeychain,
        };
        use crate::tempo::precompile::tip20::ITIP20;
        use crate::tempo::precompile::{LeafageStorageProvider, StorageCtx, PATH_USD_ADDRESS};
        use alloy::sol_types::{SolCall, SolError};
        use alloy::primitives::TxKind;

        let caller = Address::repeat_byte(0xd1);
        let key_id = Address::repeat_byte(0xd2);
        let allowed_recipient = Address::repeat_byte(0xd3);
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T4);
        evm.tx.base_mut().gas_limit = 1_000_000;
        evm.tx.caller = caller;
        evm.tx.tempo_fields = Some(TempoTxFields {
            is_keychain: true,
            key_id: Some(key_id),
            sig_type: TempoSigType::Secp256k1,
            ..Default::default()
        });

        let mut storage = LeafageStorageProvider::new_max_gas(&mut evm.evm, TempoHardfork::T4);
        StorageCtx::enter(&mut storage, || {
            let mut keychain = AccountKeychain::new();
            keychain.set_tx_origin(caller)?;
            keychain.authorize_key_with_restrictions(
                caller,
                key_id,
                IAccountKeychain::SignatureType::Secp256k1,
                IAccountKeychain::KeyRestrictions {
                    expiry: u64::MAX,
                    enforceLimits: false,
                    limits: Vec::new(),
                    allowAnyCalls: false,
                    allowedCalls: vec![IAccountKeychain::CallScope {
                        target: PATH_USD_ADDRESS,
                        selectorRules: vec![IAccountKeychain::SelectorRule {
                            selector: ITIP20::transferCall::SELECTOR.into(),
                            recipients: vec![allowed_recipient],
                        }],
                    }],
                },
                None,
            )
        })
        .unwrap();
        drop(storage);

        let allowed = TempoCall {
            to: TxKind::Call(PATH_USD_ADDRESS),
            value: U256::ZERO,
            input: ITIP20::transferCall {
                to: allowed_recipient,
                amount: U256::ONE,
            }
            .abi_encode()
            .into(),
        };
        let mut remaining_gas = 1_000_000;
        let result = prevalidate_keychain_call_scopes(&mut evm.evm, &evm.tx,
            std::slice::from_ref(&allowed),
            &mut remaining_gas,
        )
        .unwrap();
        assert!(result.is_none());
        assert!(remaining_gas < 1_000_000);

        let denied = TempoCall {
            input: ITIP20::transferCall {
                to: Address::repeat_byte(0xd4),
                amount: U256::ONE,
            }
            .abi_encode()
            .into(),
            ..allowed
        };
        let mut remaining_gas = 1_000_000;
        let result = prevalidate_keychain_call_scopes(&mut evm.evm, &evm.tx,
            std::slice::from_ref(&denied),
            &mut remaining_gas,
        )
        .unwrap()
        .expect("out-of-scope call must return a failed frame");
        assert_eq!(result.stop, InstrStop::Revert);
        IAccountKeychain::CallNotAllowed::abi_decode(&result.output)
            .expect("failed frame must contain CallNotAllowed");
        assert!(remaining_gas < 1_000_000);
    }

    #[test]
    fn test_set_keychain_transaction_key_not_set_without_key_id() {
        let mut evm = make_evm();
        let (transaction_key_slot, _) = transient_slots(TempoHardfork::default());
        // No key_id → set_keychain_transaction_key not called
        // Verify the active slot stays zero
        let val = evm
            .state_mut()
            .tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(transaction_key_slot));
        assert_eq!(val, U256::ZERO, "transaction_key should be zero when key_id absent");
    }

    #[test]
    fn test_keychain_transient_storage_tracks_layout_boundaries() {
        let caller = Address::with_last_byte(0xAA);
        let key_id = Address::with_last_byte(0xBB);

        for (spec, expected_slots) in [
            (TempoHardfork::T2, (2, 3)),
            (TempoHardfork::T3, (3, 4)),
            (TempoHardfork::T4, (3, 4)),
            (TempoHardfork::T5, (4, 5)),
            (TempoHardfork::T10, (4, 5)),
        ] {
            assert_eq!(transient_slots(spec), expected_slots);

            let mut evm = make_evm_with_spec(spec);
            evm.tx.caller = caller;
            set_keychain_tx_origin(&mut evm.evm, &evm.tx);
            set_keychain_transaction_key(&mut evm.evm, key_id);

            let transaction_key = evm
                .state_mut()
                .tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(expected_slots.0));
            let tx_origin = evm
                .state_mut()
                .tload(&ACCOUNT_KEYCHAIN_ADDRESS, &U256::from(expected_slots.1));
            assert_eq!(transaction_key, U256::from_be_bytes(key_id.into_word().0));
            assert_eq!(tx_origin, U256::from_be_bytes(caller.into_word().0));
        }
    }

    // ==================== validate_time_window tests ====================

    #[test]
    fn test_validate_time_window_rejects_early() {
        let result = validate_time_window(
            Some(2000), // valid_after = 2000
            None,
            1000, // block_ts = 1000 < 2000
        );
        assert!(result.is_err(), "should reject: block_ts < valid_after");
    }

    #[test]
    fn test_validate_time_window_rejects_expired() {
        let result = validate_time_window(
            None,
            Some(1000), // valid_before = 1000
            1000,       // block_ts = 1000 >= 1000
        );
        assert!(result.is_err(), "should reject: block_ts >= valid_before");
    }

    #[test]
    fn test_validate_time_window_passes_in_range() {
        let result = validate_time_window(
            Some(1000), // valid_after = 1000
            Some(2000), // valid_before = 2000
            1500,       // block_ts = 1500 (in range)
        );
        assert!(result.is_ok(), "should pass: valid_after <= block_ts < valid_before");
    }

    #[test]
    fn test_validate_time_window_none_skips() {
        let result = validate_time_window(None, None, 999999);
        assert!(result.is_ok(), "should pass when both are None");
    }

    // ==================== per-auth keychain gas test ====================

    #[test]
    fn test_aa_gas_per_auth_keychain_adds_3000() {
        use crate::tempo::tx::{TempoAuthGas, TempoCall, TempoSigType, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let fields_no_keychain = TempoTxFields {
            aa_calls: vec![TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                value: U256::ZERO,
                input: Bytes::new(),
            }],
            auth_list: vec![TempoAuthGas {
                sig_type: TempoSigType::Secp256k1,
                nonce: 1,
                is_keychain: false,
                ..Default::default()
            }],
            ..Default::default()
        };

        let fields_keychain = TempoTxFields {
            aa_calls: vec![TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                value: U256::ZERO,
                input: Bytes::new(),
            }],
            auth_list: vec![TempoAuthGas {
                sig_type: TempoSigType::Secp256k1,
                nonce: 1,
                is_keychain: true,
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut evm = make_evm();
        evm.tx.base_mut().gas_limit = 10_000_000;
        let gas_params = &evm.evm.version().gas_params;
        let hardfork = crate::tempo::hardfork::TempoHardfork::from_timestamp(1_770_908_500);

        evm.tx.tempo_fields = Some(fields_no_keychain.clone());
        let gas_no_kc = calculate_aa_batch_intrinsic_gas(
            evm.tx.tempo_fields.as_ref().unwrap(),
            gas_params,
            &evm.tx,
            hardfork,
        )
        .unwrap();

        evm.tx.tempo_fields = Some(fields_keychain.clone());
        let gas_kc = calculate_aa_batch_intrinsic_gas(
            evm.tx.tempo_fields.as_ref().unwrap(),
            gas_params,
            &evm.tx,
            hardfork,
        )
        .unwrap();

        assert_eq!(
            gas_kc.initial_regular_gas - gas_no_kc.initial_regular_gas,
            KEYCHAIN_VALIDATION_GAS,
            "keychain auth should add exactly {} gas",
            KEYCHAIN_VALIDATION_GAS
        );
    }

    // ==================== apply_eip7702_auth_list test ====================

    #[test]
    fn test_apply_eip7702_auth_list_sets_delegation_code() {
        use crate::tempo::tx::{TempoAuthGas, TempoTxFields};
        use evm2::evm::CacheDB;
        use alloy::primitives::Address;
        use evm2::AccountInfo;

        let authority = Address::with_last_byte(0xAA);
        let delegate = Address::with_last_byte(0xDD);

        let mut db = CacheDB::new(EmptyDB::default());
        // Authority must exist with nonce=0 (matching auth nonce).
        db.insert_account_info(&authority, AccountInfo { nonce: 0, ..Default::default() });

        let mut cfg = TestCfg::new_with_spec(TempoHardfork::default());
        cfg.chain_id = 4217;
        let mut block_env = TempoBlockEnv::default();
        block_env.timestamp = alloy::primitives::U256::from(1_770_908_500u64);
        block_env.gas_limit = U256::from(100_000_000);
        let env = TestEnv::new(cfg, block_env);
        let mut evm = TestEvm { evm: test_evm(env, db), tx: TempoTxEnv::default() };

        evm.tx.tempo_fields = Some(TempoTxFields {
            auth_list: vec![TempoAuthGas {
                nonce: 0,
                authority: Some(authority),
                delegate: Some(delegate),
                chain_id: Some(U256::from(4217)),
                ..Default::default()
            }],
            ..Default::default()
        });

        let refund = TempoHandler::apply_eip7702_auth_list(&mut evm.evm, &evm.tx).unwrap();

        // T1+ → no refund
        assert_eq!(refund, 0, "T1+ should return 0 refund");

        // Verify authority's code is set to EIP-7702 delegation.
        let code = evm.state_mut().account(&authority).unwrap().load_code().unwrap();
        assert!(
            code.is_eip7702(),
            "authority's code should be EIP-7702 delegation, got: {:?}",
            code
        );
    }

    #[test]
    fn test_apply_eip7702_auth_list_skips_gas_only_entries() {
        use crate::tempo::tx::{TempoAuthGas, TempoTxFields};

        let mut evm = make_evm();
        evm.tx.tempo_fields = Some(TempoTxFields {
            auth_list: vec![TempoAuthGas {
                nonce: 1,
                is_keychain: false,
                // No authority/delegate → gas-only entry
                ..Default::default()
            }],
            ..Default::default()
        });

        // Should not panic and should delegate to MainnetHandler (which returns 0 for non-0x04)
        let result = TempoHandler::apply_eip7702_auth_list(&mut evm.evm, &evm.tx);
        assert!(result.is_ok());
    }

    // ==================== validate_env rejection tests ====================

    /// Helper: construct an AA tx for validate_env tests.
    fn make_aa_tx_for_validate(
        calls: Vec<crate::tempo::tx::TempoCall>,
    ) -> crate::tempo::tx::TempoTxEnv {
        use crate::tempo::tx::{TempoTxEnv, TempoTxFields};
        use alloy::primitives::Address;
        TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: calls,
                ..Default::default()
            }),
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::with_last_byte(0x01),
                gas_limit: 10_000_000,
                nonce: 1,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        }
    }

    #[test]
    fn load_accounts_warms_aa_caller_and_first_call_target() {
        use crate::tempo::tx::TempoCall;
        use alloy::primitives::TxKind;

        let first = Address::repeat_byte(0x21);
        let last = Address::repeat_byte(0x22);
        let mut tx = make_aa_tx_for_validate(vec![
            TempoCall {
                to: TxKind::Call(first),
                ..Default::default()
            },
            TempoCall {
                to: TxKind::Call(last),
                ..Default::default()
            },
        ]);
        // The helper's caller is a precompile, which is warm anyway.
        tx.caller = Address::repeat_byte(0x23);
        let mut evm = make_evm_with_spec(TempoHardfork::T12);
        TempoHandler::load_accounts(&mut evm.evm, &tx);
        let warm = evm.evm.state().prewarm_set();
        assert!(warm.is_warm(&tx.caller));
        assert!(warm.is_warm(&first));
        assert!(!warm.is_warm(&last));
    }

    #[test]
    fn batch_prewarms_every_call_target_before_t14() {
        use crate::tempo::tx::TempoCall;
        use alloy::primitives::TxKind;

        let targets = [Address::repeat_byte(0x21), Address::repeat_byte(0x22)];
        let calls: Vec<TempoCall> = targets
            .iter()
            .map(|target| TempoCall {
                to: TxKind::Call(*target),
                ..Default::default()
            })
            .collect();
        let tx = make_aa_tx_for_validate(calls.clone());
        let mut evm = make_evm_with_spec(TempoHardfork::T12);
        let result =
            execute_multi_call(&mut evm.evm, &tx, GasTracker::new(1_000_000), &calls).unwrap();
        assert!(result.is_success());
        let warm = evm.evm.state().prewarm_set();
        assert!(targets.iter().all(|target| warm.is_warm(target)));
    }

    #[test]
    fn validate_env_rejects_aa_priority_fee_above_max_fee() {
        use crate::tempo::tx::TempoCall;
        use alloy::primitives::TxKind;

        for (priority_fee, basefee, expected) in [
            (2, 0, Some("priority")),
            (1, 2, Some("basefee")),
            (1, 1, None),
        ] {
            let mut tx = make_aa_tx_for_validate(vec![TempoCall {
                to: TxKind::Call(Address::repeat_byte(0x21)),
                ..Default::default()
            }]);
            {
                let mut base = tx.base_mut();
                base.tx_type = 2;
                base.gas_price = 1;
                base.gas_priority_fee = Some(priority_fee);
            }
            let mut evm = make_evm_with_spec(TempoHardfork::T12);
            let mut block = *evm.evm.block();
            block.basefee = U256::from(basefee);
            evm.evm.set_block(block);
            let result = TempoHandler::validate_env(&mut evm.evm, &tx);
            match expected {
                Some("priority") => assert!(
                    matches!(result, Err(HandlerError::PriorityFeeGreaterThanMaxFee)),
                    "{result:?}"
                ),
                Some(_) => assert!(
                    matches!(result, Err(HandlerError::FeeCapLessThanBaseFee { .. })),
                    "{result:?}"
                ),
                None => assert!(result.is_ok(), "{result:?}"),
            }
        }
    }

    #[test]
    fn test_validate_env_rejects_value_transfer() {
        use crate::tempo::tx::TempoTxEnv;

        let mut evm = make_evm();
        let tx = TempoTxEnv {
            tempo_fields: None,
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::with_last_byte(0x01),
                gas_limit: 10_000_000,
                value: U256::from(1u64), // non-zero value
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };
        let result = evm.transact_detached(tx);
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("value transfer not allowed"),
            "expected 'value transfer not allowed', got: {err}"
        );
    }

    #[test]
    fn test_validate_env_rejects_empty_calls() {
        let mut evm = make_evm();
        let tx = make_aa_tx_for_validate(vec![]); // empty aa_calls
        let result = evm.transact_detached(tx);
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("AA calls list cannot be empty"),
            "expected 'AA calls list cannot be empty', got: {err}"
        );
    }

    #[test]
    fn test_validate_env_rejects_create_not_first() {
        use crate::tempo::tx::TempoCall;
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let mut evm = make_evm();
        let calls = vec![
            TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                value: U256::ZERO,
                input: Bytes::new(),
            },
            TempoCall {
                to: TxKind::Create, // CREATE as second call
                value: U256::ZERO,
                input: Bytes::new(),
            },
        ];
        let tx = make_aa_tx_for_validate(calls);
        let result = evm.transact_detached(tx);
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("only the first call"),
            "expected 'only the first call', got: {err}"
        );
    }

    #[test]
    fn test_validate_env_rejects_create_with_auth_list() {
        use crate::tempo::tx::{TempoAuthGas, TempoCall, TempoTxEnv, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let mut evm = make_evm();
        let tx = TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: vec![TempoCall {
                    to: TxKind::Create,
                    value: U256::ZERO,
                    input: Bytes::new(),
                }],
                auth_list: vec![TempoAuthGas {
                    sig_type: crate::tempo::tx::TempoSigType::Secp256k1,
                    nonce: 1,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::with_last_byte(0x01),
                gas_limit: 10_000_000,
                nonce: 1,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };
        let result = evm.transact_detached(tx);
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("calls cannot contain CREATE when authorization list"),
            "expected 'calls cannot contain CREATE when authorization list', got: {err}"
        );
    }

    /// Writer rejects too-low intrinsic and EIP-7623 floor gas with
    /// InvalidTransaction errors for plain and AA transactions
    /// (handler.rs:2122-2145), which estimate bisection recognizes.
    #[test]
    fn initial_tx_gas_rejects_intrinsic_and_floor_as_invalid_transaction() {
        use crate::tempo::tx::{TempoCall, TempoTxEnv, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        // 1000 non-zero bytes: intrinsic 21000 + 16000, floor 21000 + 40000.
        let data = Bytes::from(vec![0xff; 1000]);
        let to = TxKind::Call(Address::with_last_byte(0x02));
        for aa in [false, true] {
            for (gas_limit, expected) in [
                (
                    30_000,
                    HandlerError::IntrinsicGasTooLow {
                        got: 30_000,
                        required: 37_000,
                    },
                ),
                (
                    40_000,
                    HandlerError::GasLimitBelowFloor {
                        got: 40_000,
                        required: 61_000,
                    },
                ),
            ] {
                let mut tx = TempoTxEnv::default();
                tx.caller = Address::with_last_byte(0x01);
                tx.base_mut().kind = to;
                tx.base_mut().nonce = 1;
                tx.base_mut().gas_limit = gas_limit;
                tx.base_mut().chain_id = Some(4217);
                if aa {
                    tx.tempo_fields = Some(TempoTxFields {
                        aa_calls: vec![TempoCall {
                            to,
                            value: U256::ZERO,
                            input: data.clone(),
                        }],
                        ..Default::default()
                    });
                } else {
                    tx.base_mut().data = data.clone();
                }
                let mut evm = make_evm_with_spec(TempoHardfork::T8);
                evm.tx = tx;
                let error = TempoHandler::validate_initial_tx_gas(&mut evm.evm, &evm.tx)
                    .unwrap_err();
                assert_eq!(error, expected, "aa={aa}");
            }
        }
    }

    /// Writer rejects a keychain-signed T3+ tx whose first call is CREATE in
    /// validate_env, before any pre-execution state change.
    /// Writer validates a signed key authorization in validate_env in a fixed
    /// order with its own error variants (handler.rs:1838-2023).
    #[test]
    fn signed_key_authorization_errors_follow_writer_order() {
        use crate::tempo::fee_payer::{KeyAuthorization, SignatureType, TokenLimit};
        use crate::tempo::tx::{TempoCall, TempoKeyAuthGas};
        use p256::ecdsa::SigningKey;
        use p256::elliptic_curve::rand_core::OsRng;
        use alloy::primitives::TxKind;
        use alloy::primitives::B256;

        let root_key = SigningKey::random(&mut OsRng);
        let root = p256_address(&root_key);
        let other_key = SigningKey::random(&mut OsRng);
        let other = p256_address(&other_key);
        let base = KeyAuthorization {
            chain_id: 4217,
            key_type: SignatureType::P256,
            key_id: Address::repeat_byte(0x42),
            expiry: None,
            limits: None,
            allowed_calls: None,
            witness: None,
            is_admin: false,
            account: None,
        };
        let invalid = |reason: &str| TempoInvalidTransaction::KeychainValidationFailed {
            reason: reason.to_string(),
        };
        let cases = [
            // Access key authorizing another key: before the chain ID.
            (
                TempoHardfork::T4,
                Some(other),
                KeyAuthorization {
                    chain_id: 1,
                    ..base.clone()
                },
                &root_key,
                TempoInvalidTransaction::AccessKeyCannotAuthorizeOtherKeys,
            ),
            // T6-only fields: before the root signature.
            (
                TempoHardfork::T4,
                None,
                KeyAuthorization {
                    is_admin: true,
                    ..base.clone()
                },
                &other_key,
                invalid("T6 key authorization fields are not active before T6"),
            ),
            // Root signature: before the chain ID and the witness gate.
            (
                TempoHardfork::T4,
                None,
                KeyAuthorization {
                    chain_id: 1,
                    witness: Some(B256::ZERO),
                    ..base.clone()
                },
                &other_key,
                TempoInvalidTransaction::KeyAuthorizationNotSignedByRoot {
                    expected: root,
                    actual: other,
                },
            ),
            // Chain ID: before the witness gate.
            (
                TempoHardfork::T4,
                None,
                KeyAuthorization {
                    chain_id: 1,
                    witness: Some(B256::ZERO),
                    ..base.clone()
                },
                &root_key,
                TempoInvalidTransaction::KeyAuthorizationChainIdMismatch {
                    expected: 4217,
                    got: 1,
                },
            ),
            // Witness: before the T3 gates.
            (
                TempoHardfork::T2,
                None,
                KeyAuthorization {
                    witness: Some(B256::ZERO),
                    allowed_calls: Some(vec![]),
                    ..base.clone()
                },
                &root_key,
                invalid("key authorization witnesses are not active before T5"),
            ),
            // Periodic limits: before call scopes.
            (
                TempoHardfork::T2,
                None,
                KeyAuthorization {
                    limits: Some(vec![TokenLimit {
                        token: Address::ZERO,
                        limit: U256::ONE,
                        period: 1,
                    }]),
                    allowed_calls: Some(vec![]),
                    ..base.clone()
                },
                &root_key,
                invalid("periodic token limits are not active before T3"),
            ),
            (
                TempoHardfork::T6,
                None,
                KeyAuthorization {
                    account: Some(other),
                    ..base.clone()
                },
                &root_key,
                invalid("key authorization account mismatch"),
            ),
        ];
        for (spec, tx_key, authorization, signer, expected) in cases {
            let mut tx = make_aa_tx_for_validate(vec![TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                ..Default::default()
            }]);
            tx.caller = root;
            let fields = tx.tempo_fields.as_mut().unwrap();
            fields.sig_type = TempoSigType::P256;
            fields.is_keychain = tx_key.is_some();
            fields.key_id = tx_key;
            fields.key_auth = Some(TempoKeyAuthGas {
                signed_authorization: Some(sign_key_authorization(authorization, signer)),
                ..Default::default()
            });
            let mut evm = make_evm_with_spec(spec);
            evm.tx = tx;
            let result = TempoHandler::validate_env(&mut evm.evm, &evm.tx);
            match result.map_err(|e| tempo_error(&e).cloned()) {
                Err(Some(error)) => assert_eq!(error, expected, "{spec:?}"),
                other => panic!("{spec:?}: expected {expected:?}, got {other:?}"),
            }
        }
    }

    /// Writer reports an existing access key failure as
    /// KeychainValidationFailed { reason: format!("{e:?}") } (handler.rs:1331-1333).
    #[test]
    fn existing_keychain_failure_uses_writer_reason() {
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T6);
        evm.tx.caller = Address::repeat_byte(0x11);
        evm.tx.tempo_fields = Some(TempoTxFields {
            is_keychain: true,
            key_id: Some(Address::repeat_byte(0x42)),
            ..Default::default()
        });
        let result = validate_existing_keychain_transaction(&mut evm.evm, &evm.tx);
        match result.map_err(|e| tempo_error(&e).cloned()) {
            Err(Some(TempoInvalidTransaction::KeychainValidationFailed { reason })) => {
                assert_eq!(reason, "AccountKeychainError(KeyNotFound(KeyNotFound))")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn t3_validate_env_rejects_access_key_create_first_call() {
        use crate::tempo::tx::TempoCall;
        use alloy::primitives::TxKind;

        for (spec, keychain, rejected) in [
            (TempoHardfork::T2, true, false),
            (TempoHardfork::T3, false, false),
            (TempoHardfork::T3, true, true),
            (TempoHardfork::T11, true, true),
        ] {
            let mut tx = make_aa_tx_for_validate(vec![TempoCall {
                to: TxKind::Create,
                ..Default::default()
            }]);
            let fields = tx.tempo_fields.as_mut().unwrap();
            fields.is_keychain = keychain;
            fields.key_id = keychain.then(|| Address::repeat_byte(0x42));
            let mut evm = make_evm_with_spec(spec);
            evm.tx = tx;
            let result = TempoHandler::validate_env(&mut evm.evm, &evm.tx);
            if rejected {
                assert!(
                    matches!(
            result.as_ref().map_err(tempo_error),
            Err(Some(
                            TempoInvalidTransaction::CallsValidation(
                                "access-key transactions cannot use CREATE as the first call"
                            )
                        ))
                    ),
                    "{spec:?}: {result:?}"
                );
            } else {
                assert!(result.is_ok(), "{spec:?} keychain={keychain}: {result:?}");
            }
        }
    }

    #[test]
    fn test_validate_env_rejects_expiring_nonce_without_valid_before() {
        use crate::tempo::tx::{TempoCall, TempoTxEnv, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let mut evm = make_evm();
        let tx = TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: vec![TempoCall {
                    to: TxKind::Call(Address::with_last_byte(0x01)),
                    value: U256::ZERO,
                    input: Bytes::new(),
                }],
                nonce_key: U256::MAX,      // expiring nonce
                valid_before: None,         // missing valid_before
                ..Default::default()
            }),
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::with_last_byte(0x01),
                gas_limit: 10_000_000,
                nonce: 1,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };
        let error = evm.transact_detached(tx).unwrap_err();
        assert!(
            matches!(
            tempo_error(&error),
            Some(
                    TempoInvalidTransaction::ExpiringNonceMissingValidBefore
                )
            ),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn expiring_nonce_execution_uses_t11_window_and_writes_replay_state() {
        use crate::tempo::precompile::storage_credits::StorageCredits;
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::{NONCE_PRECOMPILE_ADDRESS, STORAGE_CREDITS_ADDRESS};
        use alloy::primitives::B256;

        let timestamp = 1_770_908_500u64;
        let replay_hash = B256::repeat_byte(0x93);

        let mut t10 = make_cached_evm_with_spec(TempoHardfork::T10);
        let error = t10
            .transact_detached(expiring_nonce_tx(timestamp + 31, replay_hash))
            .unwrap_err()
            .to_string();
        assert!(error.contains("must be within 30s"), "{error}");

        let mut t11 = make_cached_evm_with_spec(TempoHardfork::T11);
        let valid_before = timestamp + 300;
        let result = t11
            .transact_detached(expiring_nonce_tx(valid_before, replay_hash))
            .unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);

        let nonce_state = |key: U256| {
            pending_slot(&result.pending_state, NONCE_PRECOMPILE_ADDRESS, key)
                .unwrap()
        };
        let seen_slot = replay_hash.mapping_slot(U256::ONE);
        let ring_slot = U256::ZERO.mapping_slot(U256::from(2));
        assert_eq!(
            nonce_state(seen_slot),
            U256::from(valid_before),
        );
        assert_eq!(
            nonce_state(ring_slot),
            U256::from_be_bytes(replay_hash.0),
        );
        assert_eq!(
            nonce_state(U256::from(3)),
            U256::ONE,
        );
        assert!(
            pending_slot(
                &result.pending_state,
                STORAGE_CREDITS_ADDRESS,
                StorageCredits::slot(NONCE_PRECOMPILE_ADDRESS),
            )
            .is_none_or(|value| value.is_zero()),
            "nonce-manager bookkeeping must not mint TIP-1060 storage credits",
        );
        assert_eq!(
            loaded_account(
                &result.pending_state,
                Address::with_last_byte(0x91)
            )
            .nonce,
            0
        );
    }

    #[test]
    fn expiring_nonce_accepts_nonzero_nonce_only_from_t12() {
        use alloy::primitives::B256;

        let valid_before = 1_770_908_500 + 300;
        for (index, nonce) in [1, (1u64 << 53) + 1, u64::MAX].into_iter().enumerate() {
            let mut tx = expiring_nonce_tx(valid_before, B256::repeat_byte(0xa0 + index as u8));
            tx.base_mut().nonce = nonce;

            let mut t11 = make_cached_evm_with_spec(TempoHardfork::T11);
            let t11_error = t11.transact_detached(tx.clone()).unwrap_err();
            assert!(
                matches!(
            tempo_error(&t11_error),
            Some(TempoInvalidTransaction::ExpiringNonceNonceNotZero)
                ),
                "nonce {nonce}: {t11_error:?}"
            );

            let mut t12 = make_cached_evm_with_spec(TempoHardfork::T12);
            let result = t12.transact_detached(tx).unwrap();
            assert!(
                result.result.is_success(),
                "nonce {nonce}: {:?}",
                result.result
            );
            // The discriminator never bumps the account nonce.
            assert_eq!(
                loaded_account(
                    &result.pending_state,
                    Address::with_last_byte(0x91)
                )
                .nonce,
                0
            );
        }
    }

    #[test]
    fn expiring_nonce_execution_rejects_replay_after_commit() {
        use alloy::primitives::B256;

        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let tx = expiring_nonce_tx(1_770_908_500 + 300, B256::repeat_byte(0x94));
        let first = evm.transact_commit(tx.clone()).unwrap();
        assert!(first.is_success(), "{first:?}");

        let error = evm.transact_detached(tx).unwrap_err();
        assert!(matches!(
            tempo_error(&error),
            Some(TempoInvalidTransaction::NonceManagerError(reason))
                if reason == "Tempo Transaction nonce error: ExpiringNonceReplay(ExpiringNonceReplay)"
        ));
        assert_eq!(
            error.to_string(),
            "nonce manager error: Tempo Transaction nonce error: ExpiringNonceReplay(ExpiringNonceReplay)"
        );
    }

    #[test]
    fn expiring_nonce_execution_reports_set_full_as_transaction_error() {
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;
        use alloy::primitives::B256;

        let old_hash = B256::repeat_byte(0x98);
        let ring_slot = U256::ZERO.mapping_slot(U256::from(2));
        let seen_slot = old_hash.mapping_slot(U256::ONE);
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        cache_db(&mut evm.evm).insert_account_storage(
            &NONCE_PRECOMPILE_ADDRESS,
            &ring_slot,
            &U256::from_be_bytes(old_hash.0),
        );
        cache_db(&mut evm.evm).insert_account_storage(
            &NONCE_PRECOMPILE_ADDRESS,
            &seen_slot,
            &U256::from(1_770_908_600u64),
        );

        let error = evm
            .transact_detached(expiring_nonce_tx(
                1_770_908_500 + 300,
                B256::repeat_byte(0x99),
            ))
            .unwrap_err();
        assert!(matches!(
            tempo_error(&error),
            Some(TempoInvalidTransaction::NonceManagerError(reason))
                if reason == "Tempo Transaction nonce error: ExpiringNonceSetFull(ExpiringNonceSetFull)"
        ));
    }

    #[test]
    fn pre_t1_max_nonce_key_is_a_regular_2d_nonce() {
        use crate::tempo::precompile::nonce::INonce;
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;
        use alloy::sol_types::SolEvent;

        let caller = Address::with_last_byte(0x91);
        let mut tx = expiring_nonce_tx(0, alloy::primitives::B256::ZERO);
        tx.tempo_fields.as_mut().unwrap().valid_before = None;
        tx.unique_tx_identifier = None;

        let mut evm = make_cached_evm_with_spec(TempoHardfork::Genesis);
        let result = evm.transact_detached(tx).expect("pre-T1 MAX key is valid");
        assert!(result.result.is_success(), "{:?}", result.result);

        let slot = U256::MAX.mapping_slot(caller.mapping_slot(U256::ZERO));
        assert_eq!(
            pending_slot(&result.pending_state, NONCE_PRECOMPILE_ADDRESS, slot).unwrap(),
            U256::ONE,
        );
        assert!(result.result.logs.iter().any(|log| {
            log.address == NONCE_PRECOMPILE_ADDRESS
                && log.topics()[0] == INonce::NonceIncremented::SIGNATURE_HASH
        }));
    }

    #[test]
    fn pre_t1b_expiring_nonce_uses_per_transaction_hash() {
        use alloy::primitives::B256;

        let timestamp = 1_770_908_500u64;
        let fixed_identifier = B256::repeat_byte(0x55);
        let mut first = expiring_nonce_tx(timestamp + 30, B256::repeat_byte(0x01));
        first.unique_tx_identifier = Some(fixed_identifier);
        let mut second = expiring_nonce_tx(timestamp + 30, B256::repeat_byte(0x02));
        second.unique_tx_identifier = Some(fixed_identifier);

        let mut evm = make_cached_evm_with_spec(TempoHardfork::T1A);
        assert!(evm.transact_commit(first.clone()).unwrap().is_success());
        assert!(evm.transact_commit(second).unwrap().is_success());

        let error = evm.transact_detached(first).unwrap_err().to_string();
        assert!(error.contains("ExpiringNonceReplay"), "{error}");
    }

    #[test]
    fn stateful_batch_context_distinguishes_entries_but_rejects_replay() {
        use alloy::primitives::B256;

        let block_hash = B256::repeat_byte(0x71);
        for spec in [
            TempoHardfork::T1,
            TempoHardfork::T1A,
            TempoHardfork::T1B,
            TempoHardfork::T10,
            TempoHardfork::T11,
        ] {
            let valid_before = 1_770_908_500 + 30;
            let mut first = expiring_nonce_tx(valid_before, B256::ZERO);
            first.unique_tx_identifier = Some(crate::tempo::tx::RPC_SIMULATION_UNIQUE_TX_IDENTIFIER);
            let mut second = first.clone();
            first.set_stateful_simulation_context(block_hash, 0);
            second.set_stateful_simulation_context(block_hash, 1);
            assert_ne!(
                first.stateful_simulation_replay_id,
                second.stateful_simulation_replay_id
            );
            assert_eq!(first.unique_tx_identifier, second.unique_tx_identifier);
            assert_eq!(first.tx_hash, B256::ZERO);

            let mut evm = make_cached_evm_with_spec(spec);
            assert!(
                evm.transact_commit(first.clone()).unwrap().is_success(),
                "{spec:?}"
            );
            assert!(
                evm.transact_commit(second).unwrap().is_success(),
                "{spec:?}"
            );
            let error = evm.transact_detached(first.clone()).unwrap_err().to_string();
            assert!(error.contains("ExpiringNonceReplay"), "{spec:?}: {error}");

            // Another request has a fresh memory DB, not a persistent replay set.
            let mut fresh = make_cached_evm_with_spec(spec);
            assert!(fresh.transact_commit(first).unwrap().is_success());
        }
    }

    #[test]
    fn expiring_nonce_marker_survives_execution_revert() {
        use evm2::bytecode::Bytecode;
        use alloy::primitives::B256;
        use alloy::primitives::Bytes;
        use evm2::AccountInfo;

        let target = Address::with_last_byte(0x92);
        let code = Bytecode::new_legacy(Bytes::from_static(&[0x5f, 0x5f, 0xfd]));
        for spec in [TempoHardfork::T1A, TempoHardfork::T1B, TempoHardfork::T11] {
            for stateful in [false, true] {
                let mut evm = make_cached_evm_with_spec(spec);
                cache_db(&mut evm.evm).insert_account_info(
                    &target,
                    AccountInfo {
                        code_hash: code.hash_slow(),
                        code: Some(code.clone()),
                        ..Default::default()
                    },
                );
                let mut tx = expiring_nonce_tx(1_770_908_500 + 30, B256::repeat_byte(0x96));
                if stateful {
                    tx.set_stateful_simulation_context(B256::repeat_byte(0x71), 0);
                }
                assert!(evm.transact_commit(tx.clone()).unwrap().is_revert());
                let error = evm.transact_detached(tx).unwrap_err().to_string();
                assert!(
                    error.contains("ExpiringNonceReplay"),
                    "{spec:?}, stateful={stateful}: {error}"
                );
            }
        }
    }

    fn regular_2d_nonce_tx(kind: alloy::primitives::TxKind) -> TempoTxEnv {
        use crate::tempo::tx::{TempoCall, TempoTxFields};
        use alloy::primitives::Bytes;

        TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: vec![TempoCall {
                    to: kind,
                    value: U256::ZERO,
                    input: Bytes::new(),
                }],
                nonce_key: U256::from(7),
                ..Default::default()
            }),
            ..TestTxEnv {
                caller: Address::with_last_byte(0xa1),
                kind,
                gas_limit: 10_000_000,
                nonce: 0,
                chain_id: Some(4217),
                ..Default::default()
            }.into()
        }
    }

    #[test]
    fn nonzero_nonce_key_call_preserves_protocol_nonce_and_emits_event() {
        use crate::tempo::precompile::nonce::INonce;
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;
        use alloy::sol_types::SolEvent;
        use alloy::primitives::TxKind;

        let caller = Address::with_last_byte(0xa1);
        let nonce_key = U256::from(7);
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let result = evm
            .transact_detached(regular_2d_nonce_tx(TxKind::Call(Address::with_last_byte(0xa2))))
            .unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);
        assert_eq!(loaded_account(&result.pending_state, caller).nonce, 0);

        let slot = nonce_key.mapping_slot(caller.mapping_slot(U256::ZERO));
        assert_eq!(
            pending_slot(&result.pending_state, NONCE_PRECOMPILE_ADDRESS, slot).unwrap(),
            U256::ONE,
        );
        assert!(result.result.logs.iter().any(|log| {
            log.address == NONCE_PRECOMPILE_ADDRESS
                && log.topics()[0] == INonce::NonceIncremented::SIGNATURE_HASH
        }));
    }

    #[test]
    fn nonzero_nonce_key_create_increments_protocol_nonce_once() {
        use alloy::primitives::TxKind;

        let caller = Address::with_last_byte(0xa1);
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let result = evm.transact_detached(regular_2d_nonce_tx(TxKind::Create)).unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);
        assert_eq!(loaded_account(&result.pending_state, caller).nonce, 1);
    }

    /// A protocol-nonce AA transaction whose envelope kind differs from its calls,
    /// as RPC builds it: no top-level `to` gives a Create envelope, and a
    /// top-level `to` is appended as the last call.
    fn protocol_nonce_aa_tx(
        envelope: alloy::primitives::TxKind,
        envelope_input: alloy::primitives::Bytes,
        calls: Vec<alloy::primitives::TxKind>,
    ) -> TempoTxEnv {
        use crate::tempo::tx::{TempoCall, TempoTxFields};
        use alloy::primitives::Bytes;

        TempoTxEnv {
            tempo_fields: Some(TempoTxFields {
                aa_calls: calls
                    .into_iter()
                    .map(|to| TempoCall {
                        to,
                        value: U256::ZERO,
                        input: Bytes::new(),
                    })
                    .collect(),
                ..Default::default()
            }),
            ..TestTxEnv {
                caller: Address::with_last_byte(0xa1),
                kind: envelope,
                data: envelope_input,
                gas_limit: 10_000_000,
                nonce: 0,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        }
    }

    #[test]
    fn protocol_nonce_aa_first_call_increments_nonce_without_top_level_to() {
        use alloy::primitives::{Bytes, TxKind};

        let caller = Address::with_last_byte(0xa1);
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let tx = protocol_nonce_aa_tx(
            TxKind::Create,
            Bytes::new(),
            vec![TxKind::Call(Address::with_last_byte(0xa2))],
        );
        let result = evm.transact_detached(tx).unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);
        assert_eq!(loaded_account(&result.pending_state, caller).nonce, 1);
    }

    #[test]
    fn protocol_nonce_aa_first_create_uses_current_nonce_with_top_level_to() {
        use alloy::primitives::{Bytes, TxKind};

        let caller = Address::with_last_byte(0xa1);
        let target = Address::with_last_byte(0xa2);
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let tx = protocol_nonce_aa_tx(
            TxKind::Call(target),
            Bytes::new(),
            vec![TxKind::Create, TxKind::Call(target)],
        );
        let result = evm.transact_detached(tx).unwrap();
        assert!(result.result.is_success(), "{:?}", result.result);
        assert_eq!(loaded_account(&result.pending_state, caller).nonce, 1);
        // Writer deploys at create(caller, 0); a contract starts at nonce 1.
        assert_eq!(
            loaded_account(&result.pending_state, caller.create(0)).nonce,
            1
        );
        assert!(result
            .pending_state
            .account_changes_for(&caller.create(1))
            .is_none());
    }

    #[test]
    fn aa_initcode_limit_applies_to_calls_not_envelope() {
        use alloy::primitives::{Bytes, TxKind};

        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let oversized = Bytes::from(vec![0u8; evm.version().max_initcode_size + 1]);
        let tx = protocol_nonce_aa_tx(
            TxKind::Create,
            oversized,
            vec![TxKind::Call(Address::with_last_byte(0xa2))],
        );
        TempoHandler::validate_env(&mut evm.evm, &tx).unwrap();
    }

    #[test]
    fn aa_value_check_applies_to_calls_not_envelope() {
        use alloy::primitives::{Bytes, TxKind};

        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        let mut tx = protocol_nonce_aa_tx(
            TxKind::Create,
            Bytes::new(),
            vec![TxKind::Call(Address::with_last_byte(0xa2))],
        );
        tx.base_mut().value = U256::ONE;
        TempoHandler::validate_env(&mut evm.evm, &tx).unwrap();
    }

    #[test]
    fn fresh_account_2d_create_adds_new_account_intrinsic_gas() {
        use alloy::primitives::TxKind;
        use evm2::AccountInfo;

        let caller = Address::with_last_byte(0xa1);
        let mut fresh = make_cached_evm_with_spec(TempoHardfork::T11);
        let mut existing = make_cached_evm_with_spec(TempoHardfork::T11);
        cache_db(&mut existing.evm).insert_account_info(
            &caller,
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        );

        let mut tx = regular_2d_nonce_tx(TxKind::Create);
        tx.base_mut().nonce = 1;
        fresh.tx = tx.clone();
        existing.tx = tx;

        let fresh_gas = TempoHandler::validate_initial_tx_gas(&mut fresh.evm, &fresh.tx).unwrap();
        let existing_gas =
            TempoHandler::validate_initial_tx_gas(&mut existing.evm, &existing.tx).unwrap();
        assert_eq!(
            fresh_gas.initial_regular_gas - existing_gas.initial_regular_gas,
            fresh.version().gas_params.get(GasId::NewAccountCost),
        );
    }

    #[test]
    fn fresh_account_expiring_create_adds_new_account_intrinsic_gas() {
        use alloy::primitives::TxKind;
        use evm2::AccountInfo;

        let caller = Address::with_last_byte(0xa1);
        let mut fresh = make_cached_evm_with_spec(TempoHardfork::T11);
        let mut existing = make_cached_evm_with_spec(TempoHardfork::T11);
        cache_db(&mut existing.evm).insert_account_info(
            &caller,
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        );

        let mut tx = regular_2d_nonce_tx(TxKind::Create);
        let fields = tx.tempo_fields.as_mut().unwrap();
        fields.nonce_key = U256::MAX;
        fields.valid_before = Some(1_770_908_500 + 300);
        fresh.tx = tx.clone();
        existing.tx = tx;

        let fresh_gas = TempoHandler::validate_initial_tx_gas(&mut fresh.evm, &fresh.tx).unwrap();
        let existing_gas =
            TempoHandler::validate_initial_tx_gas(&mut existing.evm, &existing.tx).unwrap();
        assert_eq!(
            fresh_gas.initial_regular_gas - existing_gas.initial_regular_gas,
            fresh.version().gas_params.get(GasId::NewAccountCost),
        );
    }

    #[test]
    fn expiring_nonce_adds_exact_intrinsic_gas() {
        let mut evm = make_cached_evm_with_spec(TempoHardfork::T11);
        evm.tx = expiring_nonce_tx(
            1_770_908_500 + 300,
            alloy::primitives::B256::repeat_byte(0x97),
        );
        let fields = evm.tx.tempo_fields.clone().unwrap();
        let gas_params = evm.version().gas_params;
        let base = calculate_aa_batch_intrinsic_gas(
            &fields,
            &gas_params,
            &evm.tx,
            TempoHardfork::T11,
        )
        .unwrap();

        let actual = TempoHandler::validate_initial_tx_gas(&mut evm.evm, &evm.tx).unwrap();
        assert_eq!(actual.initial_regular_gas - base.initial_regular_gas, EXPIRING_NONCE_GAS);
    }

    /// A request shaped like a system transaction (from=0x0, gas=0) is validated as
    /// any other: the writer's RPC never marks a request as a system transaction.
    #[test]
    fn test_validate_env_rejects_system_shaped_request() {
        use crate::tempo::tx::TempoTxEnv;

        let mut evm = make_evm();
        let tx = TempoTxEnv {
            tempo_fields: None,
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: None,
            gas_estimation: false,
            pending_sponsor: None,
            ..TestTxEnv {
                caller: Address::ZERO,
                gas_limit: 0,
                chain_id: Some(4217),
                ..Default::default()
            }
            .into()
        };
        let error = evm.transact_detached(tx).unwrap_err();
        assert!(
            matches!(error, HandlerError::IntrinsicGasTooLow { .. }),
            "{error:?}"
        );
    }

    // ==================== key authorization gas tests ====================

    #[test]
    fn test_aa_gas_key_authorization() {
        use crate::tempo::tx::{TempoCall, TempoKeyAuthGas, TempoSigType, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let make_fields = |key_auth: Option<TempoKeyAuthGas>| TempoTxFields {
            aa_calls: vec![TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                value: U256::ZERO,
                input: Bytes::new(),
            }],
            key_auth,
            ..Default::default()
        };

        let fields_none = make_fields(None);
        let fields_with = make_fields(Some(TempoKeyAuthGas {
            sig_type: TempoSigType::Secp256k1,
            num_limits: 0,
            scope_counts: Default::default(),
            has_witness: false,
            is_admin: false,
            signed_authorization: None,
        }));

        let mut evm = make_evm();
        evm.tx.base_mut().gas_limit = 10_000_000;
        let gas_params = &evm.evm.version().gas_params;
        let hardfork = crate::tempo::hardfork::TempoHardfork::from_timestamp(1_770_908_500);

        evm.tx.tempo_fields = Some(fields_none.clone());
        let gas_none = calculate_aa_batch_intrinsic_gas(
            evm.tx.tempo_fields.as_ref().unwrap(),
            gas_params,
            &evm.tx,
            hardfork,
        )
        .unwrap();

        evm.tx.tempo_fields = Some(fields_with.clone());
        let gas_with = calculate_aa_batch_intrinsic_gas(
            evm.tx.tempo_fields.as_ref().unwrap(),
            gas_params,
            &evm.tx,
            hardfork,
        )
        .unwrap();

        // key_auth with secp256k1 and 0 limits:
        // key_auth_gas = ECRECOVER_GAS + primitive_sig_gas(Secp256k1, 0) + KEY_AUTH_BASE_GAS
        //              = 3000 + 0 + 27000 = 30000
        let expected_diff = KEY_AUTH_BASE_GAS + ECRECOVER_GAS;
        assert_eq!(
            gas_with.initial_regular_gas - gas_none.initial_regular_gas,
            expected_diff,
            "key_auth (secp256k1, 0 limits) should add {} gas",
            expected_diff
        );
    }

    #[test]
    fn test_aa_gas_key_authorization_with_limits() {
        use crate::tempo::tx::{TempoCall, TempoKeyAuthGas, TempoSigType, TempoTxFields};
        use alloy::primitives::Bytes;
        use alloy::primitives::TxKind;

        let make_fields = |num_limits: u32| TempoTxFields {
            aa_calls: vec![TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                value: U256::ZERO,
                input: Bytes::new(),
            }],
            key_auth: Some(TempoKeyAuthGas {
                sig_type: TempoSigType::Secp256k1,
                num_limits,
                scope_counts: Default::default(),
                has_witness: false,
                is_admin: false,
                signed_authorization: None,
            }),
            ..Default::default()
        };

        let mut evm = make_evm();
        evm.tx.base_mut().gas_limit = 10_000_000;
        let gas_params = &evm.evm.version().gas_params;
        let hardfork = crate::tempo::hardfork::TempoHardfork::from_timestamp(1_770_908_500);

        evm.tx.tempo_fields = Some(make_fields(0));
        let gas_0 = calculate_aa_batch_intrinsic_gas(
            evm.tx.tempo_fields.as_ref().unwrap(),
            gas_params,
            &evm.tx,
            hardfork,
        )
        .unwrap();

        evm.tx.tempo_fields = Some(make_fields(3));
        let gas_3 = calculate_aa_batch_intrinsic_gas(
            evm.tx.tempo_fields.as_ref().unwrap(),
            gas_params,
            &evm.tx,
            hardfork,
        )
        .unwrap();

        // Pre-T1B: each limit costs KEY_AUTH_PER_LIMIT_GAS (22000).
        // With 3 limits: 3 * 22000 = 66000 more than 0 limits.
        let expected_diff = 3 * KEY_AUTH_PER_LIMIT_GAS;
        assert_eq!(
            gas_3.initial_regular_gas - gas_0.initial_regular_gas,
            expected_diff,
            "3 limits should add {} gas (3 * {})",
            expected_diff,
            KEY_AUTH_PER_LIMIT_GAS
        );
    }

    /// Writer charges a key authorization signature from its real WebAuthn data
    /// (handler.rs calculate_key_authorization_gas); the mock size is only a
    /// fallback for legacy gas-only input without a signed authorization.
    #[test]
    fn key_auth_intrinsic_gas_uses_signed_webauthn_data() {
        use crate::tempo::fee_payer::{
            KeyAuthorization, PrimitiveSignature, SignatureType, SignedKeyAuthorization,
            WebAuthnSignature,
        };
        use crate::tempo::tx::{TempoCall, TempoKeyAuthGas, TempoTxFields};
        use alloy::primitives::TxKind;
        use alloy::primitives::B256;

        let mut webauthn_data = vec![0u8; 37];
        webauthn_data[32] = 0x01;
        webauthn_data.extend_from_slice(
            br#"{"type":"webauthn.get","challenge":"3q2-7wAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA","origin":"https://wallet.example","crossOrigin":false}"#,
        );
        let (tokens, _) = evm2::Version::new(evm2::SpecId::OSAKA)
            .gas_params
            .tx_calldata_tokens(&webauthn_data);
        let signed = SignedKeyAuthorization {
            authorization: KeyAuthorization {
                chain_id: 4217,
                key_type: SignatureType::P256,
                key_id: Address::repeat_byte(0x42),
                expiry: None,
                limits: None,
                allowed_calls: None,
                witness: None,
                is_admin: false,
                account: None,
            },
            signature: PrimitiveSignature::WebAuthn(WebAuthnSignature {
                r: B256::ZERO,
                s: B256::ZERO,
                pub_key_x: B256::ZERO,
                pub_key_y: B256::ZERO,
                webauthn_data: webauthn_data.into(),
            })
            .into(),
        };
        let fields = |signed_authorization| TempoTxFields {
            aa_calls: vec![TempoCall {
                to: TxKind::Call(Address::with_last_byte(0x01)),
                ..Default::default()
            }],
            key_auth: Some(TempoKeyAuthGas {
                sig_type: TempoSigType::WebAuthn,
                signed_authorization,
                ..Default::default()
            }),
            ..Default::default()
        };

        for hardfork in [TempoHardfork::T1A, TempoHardfork::T8] {
            let evm = make_evm_with_spec(hardfork);
            let gas_params = gas_params_for(hardfork);
            let intrinsic = |fields: &TempoTxFields| {
                calculate_aa_batch_intrinsic_gas(fields, &gas_params, &evm.tx, hardfork)
                    .unwrap()
                    .initial_regular_gas
            };
            let legacy = intrinsic(&fields(None));
            let real = intrinsic(&fields(Some(signed.clone())));
            assert_eq!(
                real - legacy,
                P256_VERIFY_GAS + tokens * 4
                    - primitive_sig_gas(TempoSigType::WebAuthn, 0, TempoHardfork::T13),
                "{hardfork:?}"
            );
        }
    }

    // ==================== 2D nonce increment tests ====================

    #[test]
    fn test_increment_2d_nonce_writes_to_journal() {
        use crate::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;
        use crate::tempo::precompile::storage_types::StorageKey;

        let caller = Address::with_last_byte(0xAA);
        let nonce_key = U256::from(1);
        let mut evm = make_evm();
        evm.tx.caller = caller;
        evm.tx.tempo_fields = Some(crate::tempo::tx::TempoTxFields {
            nonce_key,
            ..Default::default()
        });

        // Before: nonce should be 0
        let slot = caller.mapping_slot(U256::ZERO);
        let slot = nonce_key.mapping_slot(slot);
        let before = evm
            .state_mut()
            .storage_slot(&NONCE_PRECOMPILE_ADDRESS, slot)
            .map(|r| r.current().saturating_to::<u64>())
            .unwrap_or(0);
        assert_eq!(before, 0, "nonce should be 0 before increment");

        // Act
        increment_2d_nonce_if_needed(&mut evm.evm, &evm.tx).unwrap();

        // After: nonce should be 1
        let after = evm
            .state_mut()
            .storage_slot(&NONCE_PRECOMPILE_ADDRESS, slot)
            .map(|r| r.current().saturating_to::<u64>())
            .unwrap_or(0);
        assert_eq!(after, 1, "nonce should be 1 after increment");
    }

    #[test]
    fn test_increment_2d_nonce_skips_protocol_nonce() {
        let mut evm = make_evm();
        evm.tx.tempo_fields = Some(crate::tempo::tx::TempoTxFields {
            nonce_key: U256::ZERO, // protocol nonce
            ..Default::default()
        });
        // Should not panic or modify anything
        increment_2d_nonce_if_needed(&mut evm.evm, &evm.tx).unwrap();
    }

    #[test]
    fn test_increment_2d_nonce_skips_expiring_nonce() {
        let mut evm = make_evm();
        evm.tx.tempo_fields = Some(crate::tempo::tx::TempoTxFields {
            nonce_key: U256::MAX, // expiring nonce
            ..Default::default()
        });
        // Should not panic or modify anything
        increment_2d_nonce_if_needed(&mut evm.evm, &evm.tx).unwrap();
    }

    #[test]
    fn test_increment_2d_nonce_no_tempo_fields() {
        let mut evm = make_evm();
        // No tempo_fields at all (standard tx)
        increment_2d_nonce_if_needed(&mut evm.evm, &evm.tx).unwrap();
        // Should not panic
    }

    #[test]
    fn test_increment_2d_nonce_propagates_overflow() {
        use crate::tempo::precompile::storage_types::StorageKey;
        use crate::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;

        let caller = Address::with_last_byte(0xaa);
        let nonce_key = U256::from(9);
        let slot = nonce_key.mapping_slot(caller.mapping_slot(U256::ZERO));
        let mut evm = make_evm();
        evm.tx.caller = caller;
        evm.tx.tempo_fields = Some(crate::tempo::tx::TempoTxFields {
            nonce_key,
            ..Default::default()
        });
        evm.state_mut()
            .storage_slot(&NONCE_PRECOMPILE_ADDRESS, slot)
            .unwrap()
            .set(U256::from(u64::MAX));

        let error = increment_2d_nonce_if_needed(&mut evm.evm, &evm.tx).unwrap_err();
        assert!(matches!(
            tempo_error(&error),
            Some(TempoInvalidTransaction::NonceManagerError(reason))
                if reason == "Tempo Transaction nonce error: NonceOverflow(NonceOverflow)"
        ));
        assert_eq!(
            evm.state_mut()
                .storage_slot(&NONCE_PRECOMPILE_ADDRESS, slot)
                .unwrap()
                .current(),
            U256::from(u64::MAX),
        );
    }

    // ========================================================================
    // key_auth_gas hardfork branch tests (T1B / T2 / T3 / T4)
    // ========================================================================

    fn gas_params_for(hf: TempoHardfork) -> GasParams {
        let mut gp = evm2::Version::new(evm2::SpecId::from(hf)).gas_params;
        if hf.is_t1() {
            for (id, cost) in [
                (GasId::SstoreSetWithoutLoadCost, 250_000),
                (GasId::Create, 500_000),
                (GasId::TxCreateCost, 500_000),
                (GasId::NewAccountCost, 250_000),
                (GasId::NewAccountCostForSelfdestruct, 250_000),
                (GasId::CodeDepositCost, 1_000),
                (GasId::TxEip7702PerEmptyAccountCost, 12_500),
            ] {
                gp.set(id, cost);
            }
        }
        if hf.is_t7() {
            for (id, cost) in [
                (GasId::SstoreSetWithoutLoadCost, 5_000),
                (GasId::SstoreSetRefund, 5_000),
                (GasId::SstoreClearingSlotRefund, 0),
            ] {
                gp.set(id, cost);
            }
        }
        gp
    }

    /// Builds the precise-SSTORE branch (T1B+) expected value for a given
    /// `limit_slots` count and an optional T4 base-scope surcharge.
    fn expected_t1b_plus(
        hf: TempoHardfork,
        sig_type: TempoSigType,
        limit_slots: u64,
        scope_extra: u64,
    ) -> u64 {
        const BUFFER: u64 = 2_000;
        let gp = gas_params_for(hf);
        let sig_gas = ECRECOVER_GAS + primitive_sig_gas(sig_type, 0, TempoHardfork::T13);
        let mut sstore_cost = gp.get(GasId::SstoreSetWithoutLoadCost);
        if hf.is_t7() {
            sstore_cost += 245_000;
        }
        let sload_cost =
            gp.get(GasId::WarmStorageReadCost) + gp.get(GasId::ColdStorageAdditionalCost);
        sig_gas + sload_cost + sstore_cost * (1 + limit_slots) + BUFFER + scope_extra
    }

    #[test]
    fn key_auth_gas_pre_t1b_uses_heuristic() {
        let gp = gas_params_for(TempoHardfork::T1A);
        let g = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            2,
            &ScopeCounts::default(),
            false,
            false,
            &gp,
            TempoHardfork::T1A,
        );
        // Pre-T1B: KEY_AUTH_BASE_GAS + sig_gas(ECRECOVER) + 2 * KEY_AUTH_PER_LIMIT_GAS
        let expected = KEY_AUTH_BASE_GAS + ECRECOVER_GAS + 2 * KEY_AUTH_PER_LIMIT_GAS;
        assert_eq!(g, expected);
    }

    #[test]
    fn key_auth_gas_t1b_uses_precise_sstore() {
        let g = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            2,
            &ScopeCounts::default(),
            false,
            false,
            &gas_params_for(TempoHardfork::T1B),
            TempoHardfork::T1B,
        );
        let expected = expected_t1b_plus(TempoHardfork::T1B, TempoSigType::Secp256k1, 2, 0);
        assert_eq!(g, expected);
    }

    #[test]
    fn key_auth_gas_t2_matches_t1b_formula() {
        let g = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            3,
            &ScopeCounts::default(),
            false,
            false,
            &gas_params_for(TempoHardfork::T2),
            TempoHardfork::T2,
        );
        let expected = expected_t1b_plus(TempoHardfork::T2, TempoSigType::Secp256k1, 3, 0);
        assert_eq!(g, expected);
    }

    #[test]
    fn key_auth_gas_t3_doubles_limit_slots() {
        // T3 stores 2 slots per spending limit; no scopes -> scope_slots = 0.
        let g = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            2,
            &ScopeCounts::default(),
            false,
            false,
            &gas_params_for(TempoHardfork::T3),
            TempoHardfork::T3,
        );
        let expected = expected_t1b_plus(TempoHardfork::T3, TempoSigType::Secp256k1, 2 * 2, 0);
        assert_eq!(g, expected);
    }

    #[test]
    fn key_auth_gas_t4_adds_base_scope_gas() {
        // T4, no scope tree -> scope_slots = 0, extra_gas = BASE_SCOPE_GAS.
        let g = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            2,
            &ScopeCounts::default(),
            false,
            false,
            &gas_params_for(TempoHardfork::T4),
            TempoHardfork::T4,
        );
        let expected = expected_t1b_plus(
            TempoHardfork::T4,
            TempoSigType::Secp256k1,
            2 * 2,
            BASE_SCOPE_GAS,
        );
        assert_eq!(g, expected);
    }

    #[test]
    fn key_auth_gas_t7_restores_creditable_sstore_cost() {
        let gas = |hardfork| {
            key_auth_gas(
                primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
                2,
                &ScopeCounts::default(),
                false,
                false,
                &gas_params_for(hardfork),
                hardfork,
            )
        };

        assert_eq!(gas(TempoHardfork::T7), gas(TempoHardfork::T6));
    }

    #[test]
    fn key_auth_gas_zero_limits_per_fork() {
        // Sanity: num_limits = 0 still pays the key-write SSTORE + buffer.
        for hf in [
            TempoHardfork::T1B,
            TempoHardfork::T2,
            TempoHardfork::T3,
            TempoHardfork::T4,
        ] {
            let g = key_auth_gas(
                primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
                0,
                &ScopeCounts::default(),
                false,
                false,
                &gas_params_for(hf),
                hf,
            );
            let scope_extra = if hf.is_t4() { BASE_SCOPE_GAS } else { 0 };
            assert_eq!(
                g,
                expected_t1b_plus(hf, TempoSigType::Secp256k1, 0, scope_extra),
                "zero-limit gas mismatch on {hf:?}"
            );
        }
    }

    // ------------------------------------------------------------------------
    // call_scope_storage_slots / call_scope_extra_gas (Commit 12)
    // ------------------------------------------------------------------------

    #[test]
    fn call_scope_storage_slots_none() {
        // has_allowed_calls = false -> 0
        let s = ScopeCounts::default();
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T3), 0);
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T4), 0);
    }

    #[test]
    fn call_scope_storage_slots_empty_list() {
        // has_allowed_calls = true, empty list -> 1
        let s = ScopeCounts {
            has_allowed_calls: true,
            ..Default::default()
        };
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T3), 1);
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T4), 1);
    }

    #[test]
    fn call_scope_storage_slots_t3_formula() {
        // 1 target, 1 selector, 1 recipient (constrained)
        let s = ScopeCounts {
            has_allowed_calls: true,
            scopes: 1,
            selectors: 1,
            selector_sets: 1,
            constrained_selectors: 1,
            recipients: 1,
        };
        // T3 = 1 + 1*3 + 1*3 + 1 + 1*2 = 10
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T3), 10);
    }

    #[test]
    fn call_scope_storage_slots_t4_formula() {
        let s = ScopeCounts {
            has_allowed_calls: true,
            scopes: 1,
            selectors: 1,
            selector_sets: 1,
            constrained_selectors: 1,
            recipients: 1,
        };
        // T4 = 1 + 1*2 + 1 + 1*2 + 1 (selector_set since selectors > 0) + 1 + 1*2 = 10
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T4), 10);

        // 2 targets, 3 selectors, 2 constrained, 5 recipients:
        // T4 = 1 + 2*2 + 1 + 3*2 + 2 (selector_set per scope, 2 scopes have selectors) + 2 + 5*2
        //    = 1 + 4 + 1 + 6 + 2 + 2 + 10 = 26
        let s = ScopeCounts {
            has_allowed_calls: true,
            scopes: 2,
            selectors: 3,
            selector_sets: 2,
            constrained_selectors: 2,
            recipients: 5,
        };
        assert_eq!(call_scope_storage_slots(&s, TempoHardfork::T4), 26);

        // 2 targets, but only one has selector rules. The empty target does not
        // create a selector-set length row.
        let mixed = ScopeCounts {
            has_allowed_calls: true,
            scopes: 2,
            selectors: 1,
            selector_sets: 1,
            constrained_selectors: 0,
            recipients: 0,
        };
        assert_eq!(call_scope_storage_slots(&mixed, TempoHardfork::T4), 9);
    }

    #[test]
    fn call_scope_extra_gas_no_scopes() {
        let s = ScopeCounts::default();
        // has_allowed_calls = false still pays BASE.
        assert_eq!(call_scope_extra_gas(&s), BASE_SCOPE_GAS);
    }

    #[test]
    fn call_scope_extra_gas_with_scopes() {
        // 2 targets, 3 selectors, 5 recipients -> base + 2*TARGET + 3*SELECTOR + 5*RECIPIENT
        let s = ScopeCounts {
            has_allowed_calls: true,
            scopes: 2,
            selectors: 3,
            selector_sets: 2,
            constrained_selectors: 2,
            recipients: 5,
        };
        let expected =
            BASE_SCOPE_GAS + 2 * TARGET_SCOPE_GAS + 3 * SELECTOR_SCOPE_GAS + 5 * RECIPIENT_SCOPE_GAS;
        assert_eq!(call_scope_extra_gas(&s), expected);
    }

    #[test]
    fn key_auth_gas_t4_with_scope_counts() {
        let s = ScopeCounts {
            has_allowed_calls: true,
            scopes: 1,
            selectors: 1,
            selector_sets: 1,
            constrained_selectors: 1,
            recipients: 1,
        };
        let g = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            0,
            &s,
            false,
            false,
            &gas_params_for(TempoHardfork::T4),
            TempoHardfork::T4,
        );
        // Expected = T4 baseline (limit_slots=0, scope_slots=10) + extra_gas.
        // = sig + sload + sstore*(1 + 0 + 10) + BUFFER + extra_gas
        let gp = gas_params_for(TempoHardfork::T4);
        let sig_gas =
            ECRECOVER_GAS + primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13);
        let sstore = gp.get(GasId::SstoreSetWithoutLoadCost);
        let sload = gp.get(GasId::WarmStorageReadCost) + gp.get(GasId::ColdStorageAdditionalCost);
        let extra = BASE_SCOPE_GAS + 1 * TARGET_SCOPE_GAS + 1 * SELECTOR_SCOPE_GAS + 1 * RECIPIENT_SCOPE_GAS;
        let expected = sig_gas + sload + sstore * (1 + 0 + 10) + 2_000 + extra;
        assert_eq!(g, expected);
    }

    #[test]
    fn key_auth_gas_t5_witness_adds_sload_and_event_buffer() {
        let hardfork = TempoHardfork::T5;
        let gas_params = gas_params_for(hardfork);
        let without = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            0,
            &ScopeCounts::default(),
            false,
            false,
            &gas_params,
            hardfork,
        );
        let with = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            0,
            &ScopeCounts::default(),
            true,
            false,
            &gas_params,
            hardfork,
        );
        let sload =
            gas_params.get(GasId::WarmStorageReadCost)
                + gas_params.get(GasId::ColdStorageAdditionalCost);
        assert_eq!(with - without, sload + KEY_AUTH_EXTRA_EVENT_BUFFER);
    }

    #[test]
    fn key_auth_gas_t6_admin_adds_event_buffer() {
        let hardfork = TempoHardfork::T6;
        let gas_params = gas_params_for(hardfork);
        let regular = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            0,
            &ScopeCounts::default(),
            false,
            false,
            &gas_params,
            hardfork,
        );
        let admin = key_auth_gas(
            primitive_sig_gas(TempoSigType::Secp256k1, 0, TempoHardfork::T13),
            0,
            &ScopeCounts::default(),
            false,
            true,
            &gas_params,
            hardfork,
        );
        assert_eq!(admin - regular, KEY_AUTH_EXTRA_EVENT_BUFFER);
    }
}

#[cfg(test)]
#[path = "fee_token_tests.rs"]
mod fee_token_tests;
