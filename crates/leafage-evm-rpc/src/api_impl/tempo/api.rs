use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::{
    ApiCore, ChainCfg, Evm, EvmExecutor, GasFeeHandler, Spec, ToJsonRpcError, Tx, TxSetter,
};
use crate::api_impl::evm2::mainnet::evm::create_mainnet_txn_env;
use crate::error::{database_rpc_err, invalid_params_rpc_err, rpc_error_with_code};
use alloy::consensus::transaction::Recovered;
use alloy::consensus::Transaction as _;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::evm::DynDatabase;
use evm2::precompile::PrecompileProvider;
use evm2::registry::{HandlerResult, TxRegistry};
use evm2::TxResult;
use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::tempo::block::TempoBlockEnv;
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_chains::tempo::tx::{configurable::TempoQuorumWitness, TempoTxEnv};
use leafage_evm_chains::tempo::{
    tempo_tx_registry, TempoEvmTypes, TempoInvalidTransaction, TempoPrecompiles,
};
use leafage_evm_types::{
    BlockInfo, CallRequest, DebankErrorCode, TempoCallExtension, TempoKeyAuthGasInfo,
    TempoPrimitiveSignatureInfo,
};

/// Marker type to differentiate `TempoApiImpl` from `MainnetApiImpl`.
///
#[derive(Debug, Clone)]
pub struct TempoEvmCustomConfig;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TempoCallParams {
    #[serde(flatten)]
    tx: TempoCallExtension,
    configurable_account_simulation: Option<TempoQuorumWitness>,
    key_authorization_simulation: Option<TempoQuorumWitness>,
}

type TempoApiImpl<DB> = ApiImpl<DB, TempoHardfork, TempoEvmCustomConfig>;

impl<DB> TempoApiImpl<DB> {
    fn cfg_for_call(&self, block_env: &BlockEnvExt) -> ChainCfg<TempoHardfork> {
        let mut cfg = self.evm_cfg.cfg.clone();
        // RPC zero means unlimited, not a literal zero validation cap.
        // With no explicit cap, use Tempo's fork instead of Ethereum Osaka's.
        cfg.tx_gas_limit_cap = Some(match cfg.tx_gas_limit_cap {
            Some(0) => u64::MAX,
            Some(cap) => cap,
            None => TempoHardfork::for_chain(
                self.evm_cfg.cfg.chain_id,
                block_env.timestamp.saturating_to(),
            )
            .as_official()
            .tx_gas_limit_cap()
            .unwrap_or(u64::MAX),
        });
        cfg
    }

    /// reth prices the request before filling fee caps. An implicit cap from
    /// a blob fee must not turn a zero-priced request into a paid call.
    fn is_zero_priced_call(block_env: &TempoBlockEnv, tx: &TempoTxEnv) -> bool {
        tx.tempo_fields
            .as_ref()
            .is_some_and(|aa| aa.implicit_execution_fee)
            || tx.effective_gas_price(Some(block_env.basefee.saturating_to())) == 0
    }

    /// The gas the fee payer of `tx` can afford at its max fee: unlimited for a
    /// free transaction, an error when the balance cannot be read.
    fn payer_gas_allowance<T: evm2::EvmTypes>(
        &self,
        tx: &TempoTxEnv,
        evm: &mut evm2::Evm<'_, T>,
    ) -> RpcResult<u64> {
        let payer = tx
            .tempo_fields
            .as_ref()
            .and_then(|fields| fields.fee_payer)
            .unwrap_or(tx.caller);
        let timestamp = evm.block().timestamp.saturating_to::<u64>();
        let allowance = leafage_evm_chains::tempo::precompile::tempo_caller_gas_allowance(
            &mut *evm,
            tx,
            payer,
            tx.max_fee_per_gas(),
            timestamp,
            self.evm_cfg.cfg.chain_id,
        )
        .map_err(|error| database_rpc_err(error.to_string()))?;
        Ok(allowance.unwrap_or(u64::MAX))
    }

    /// reth lowers the basefee for zero-priced calls but preserves it for estimates.
    fn block_env_for_call(block_env: &TempoBlockEnv, tx: &TempoTxEnv) -> TempoBlockEnv {
        let mut block_env = *block_env;
        if !tx.gas_estimation && Self::is_zero_priced_call(&block_env, tx) {
            block_env.basefee = alloy::primitives::U256::ZERO;
        }
        block_env
    }
}

impl ToJsonRpcError for TempoInvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self {
            TempoInvalidTransaction::FeeTokenNotTip20 { address } => {
                jsonrpsee::types::ErrorObjectOwned::owned(
                    -32003,
                    self.to_string(),
                    Some(serde_json::json!({
                        "name": "FeeTokenNotTip20Error", "token": address.to_string(),
                    })),
                )
            }
            TempoInvalidTransaction::FeeTokenNotUsdCurrency { address, currency } => {
                jsonrpsee::types::ErrorObjectOwned::owned(
                    -32003,
                    self.to_string(),
                    Some(serde_json::json!({
                        "name": "FeeTokenNotUsdError", "token": address.to_string(),
                        "currency": currency,
                    })),
                )
            }
            TempoInvalidTransaction::NonceManagerError(_)
            | TempoInvalidTransaction::ExpiringNonceMissingValidBefore
            | TempoInvalidTransaction::ExpiringNonceNonceNotZero => {
                rpc_error_with_code(DebankErrorCode::NonceError as i32, self.to_string())
            }
            TempoInvalidTransaction::ConfigurableAccount(_)
            | TempoInvalidTransaction::KeychainPrecompileError(_) => {
                rpc_error_with_code(-32003, self.to_string())
            }
            // The official node maps these through reth EthApiError::EvmCustom.
            TempoInvalidTransaction::AccessKeyCannotAuthorizeOtherKeys
            | TempoInvalidTransaction::KeyAuthorizationSignatureRecoveryFailed
            | TempoInvalidTransaction::KeyAuthorizationNotSignedByRoot { .. }
            | TempoInvalidTransaction::KeychainValidationFailed { .. }
            | TempoInvalidTransaction::KeyAuthorizationChainIdMismatch { .. }
            | TempoInvalidTransaction::CallsValidation(_)
            | TempoInvalidTransaction::FeePayerSignatureRecoveryFailed
            | TempoInvalidTransaction::SubblockTransactionsDisabled => {
                rpc_error_with_code(-32603, format!("Revm error: {self}"))
            }
            TempoInvalidTransaction::Rejected(reason) => {
                rpc_error_with_code(DebankErrorCode::EvmFailed as i32, reason.clone())
            }
        }
    }
}

/// Derive `ScopeCounts` from a TIP-1011 `allowedCalls` wire value.
///
/// `None` → all zero, `has_allowed_calls = false`, which selects the gas
/// formula's pre-T3 branch.
/// `Some(&[])` → `has_allowed_calls = true` with all counts zero (scoped
/// deny-all; gas reflects the `BASE_SCOPE_GAS` + storage-slot reservation).
/// `Some(scopes)` → counts of targets, selectors, recipient-bearing selectors,
/// and total recipients. Matches writer's per-field accounting in
/// `crates/revm/src/handler.rs:203-244`.
fn derive_scope_counts(
    allowed_calls: Option<&[leafage_evm_types::CallScope]>,
) -> leafage_evm_chains::tempo::tx::ScopeCounts {
    use leafage_evm_chains::tempo::tx::ScopeCounts;
    match allowed_calls {
        None => ScopeCounts::default(),
        Some(scopes) => {
            let selectors_total: usize =
                scopes.iter().map(|s| s.selector_rules.len()).sum();
            let selector_sets = scopes
                .iter()
                .filter(|scope| !scope.selector_rules.is_empty())
                .count();
            let constrained_selectors: usize = scopes
                .iter()
                .flat_map(|s| &s.selector_rules)
                .filter(|r| !r.recipients.is_empty())
                .count();
            let recipients_total: usize = scopes
                .iter()
                .flat_map(|s| &s.selector_rules)
                .map(|r| r.recipients.len())
                .sum();
            ScopeCounts {
                has_allowed_calls: true,
                scopes: scopes.len() as u32,
                selectors: selectors_total as u32,
                selector_sets: selector_sets as u32,
                constrained_selectors: constrained_selectors as u32,
                recipients: recipients_total as u32,
            }
        }
    }
}

fn parse_key_authorization_signature_type(
    value: Option<&str>,
) -> Result<leafage_evm_chains::tempo::fee_payer::SignatureType, String> {
    use leafage_evm_chains::tempo::fee_payer::SignatureType;
    match value.map(str::to_ascii_lowercase).as_deref() {
        Some("secp256k1") => Ok(SignatureType::Secp256k1),
        Some("p256") => Ok(SignatureType::P256),
        Some("webauthn") => Ok(SignatureType::WebAuthn),
        Some("configurableaccount") => Ok(SignatureType::ConfigurableAccount),
        Some(value) => Err(format!("unsupported key authorization keyType: {value}")),
        None => Err("full key authorization requires keyType".into()),
    }
}

const fn tempo_sig_type_from_authorization(
    value: leafage_evm_chains::tempo::fee_payer::SignatureType,
) -> leafage_evm_chains::tempo::tx::TempoSigType {
    use leafage_evm_chains::tempo::fee_payer::SignatureType;
    use leafage_evm_chains::tempo::tx::TempoSigType;
    match value {
        SignatureType::Secp256k1 => TempoSigType::Secp256k1,
        SignatureType::P256 => TempoSigType::P256,
        SignatureType::WebAuthn => TempoSigType::WebAuthn,
        SignatureType::ConfigurableAccount => TempoSigType::ConfigurableAccount,
    }
}

/// Converts the official signed `keyAuthorization` RPC shape into the chains-layer
/// transaction primitive. A signature-less object retains the original Leafage
/// gas-only behavior and therefore returns `None`.
fn parse_signed_key_authorization(
    value: &TempoKeyAuthGasInfo,
    mock: Option<leafage_evm_chains::tempo::tx::QuorumSignature>,
) -> Result<Option<leafage_evm_chains::tempo::fee_payer::SignedKeyAuthorization>, String> {
    use leafage_evm_chains::tempo::fee_payer::{
        KeyAuthorization, P256SignatureWithPreHash, PrimitiveSignature,
        SignedKeyAuthorization, TokenLimit, WebAuthnSignature,
    };

    if value.signature.is_none() && mock.is_none() {
        return Ok(None);
    }
    let chain_id = value
        .chain_id
        .ok_or_else(|| "full key authorization requires chainId".to_string())?;
    let key_id = value
        .key_id
        .ok_or_else(|| "full key authorization requires keyId".to_string())?;
    if value.expiry == Some(0) {
        return Err("key authorization expiry must be non-zero".into());
    }

    use leafage_evm_chains::tempo::{
        fee_payer::GrantSignature, tx::configurable::decode_grant_signature,
    };
    let signature = if let Some(mock) = mock {
        // Typed writer requests decode the supplied RLP even when a simulation
        // witness subsequently replaces this attached signature.
        if let Some(TempoPrimitiveSignatureInfo::ConfigurableAccount(bytes)) = &value.signature {
            decode_grant_signature(bytes)?;
        }
        GrantSignature::Simulated(mock)
    } else {
        match value.signature.clone().expect("checked above") {
            TempoPrimitiveSignatureInfo::ConfigurableAccount(bytes) => {
                GrantSignature::Configurable(decode_grant_signature(&bytes)?)
            }
            TempoPrimitiveSignatureInfo::Secp256k1(signature) => {
                PrimitiveSignature::Secp256k1(signature).into()
            }
            TempoPrimitiveSignatureInfo::P256(signature) => {
                PrimitiveSignature::P256(P256SignatureWithPreHash {
                    r: signature.r,
                    s: signature.s,
                    pub_key_x: signature.pub_key_x,
                    pub_key_y: signature.pub_key_y,
                    pre_hash: signature.pre_hash,
                })
                .into()
            }
            TempoPrimitiveSignatureInfo::WebAuthn(signature) => {
                PrimitiveSignature::WebAuthn(WebAuthnSignature {
                    r: signature.r,
                    s: signature.s,
                    pub_key_x: signature.pub_key_x,
                    pub_key_y: signature.pub_key_y,
                    webauthn_data: signature.webauthn_data,
                })
                .into()
            }
        }
    };

    let signed = SignedKeyAuthorization {
        authorization: KeyAuthorization {
            chain_id,
            key_type: parse_key_authorization_signature_type(value.sig_type.as_deref())?,
            key_id,
            expiry: value.expiry,
            limits: value.limits.as_ref().map(|limits| {
                limits
                    .iter()
                    .map(|limit| TokenLimit {
                        token: limit.token,
                        limit: limit.limit,
                        period: limit.period,
                    })
                    .collect()
            }),
            allowed_calls: value.allowed_calls.clone(),
            witness: value.witness,
            is_admin: value.is_admin,
            account: value.account,
        },
        signature,
    };
    if let GrantSignature::Configurable(sig) = &signed.signature {
        sig.verify_approvals(signed.authorization.signature_hash())
            .map_err(|e| e.to_string())?;
    }
    Ok(Some(signed))
}

fn parse_tempo_authorization(
    value: &leafage_evm_types::TempoAuthGasInfo,
) -> RpcResult<leafage_evm_chains::tempo::tx::TempoAuthGas> {
    use leafage_evm_chains::tempo::{
        fee_payer::TempoSignedAuthorization,
        tx::{TempoAuthGas, TempoSigType},
    };
    if value
        .signature
        .as_ref()
        .is_some_and(leafage_evm_chains::tempo::tx::configurable::forbidden_auth_list_signature)
        || value
            .sig_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("configurableAccount"))
    {
        return Err(rpc_error_with_code(
            -32003,
            "configurable account signature is forbidden in this transaction role",
        ));
    }
    if value.signature.is_some() {
        let signed: TempoSignedAuthorization = serde_json::from_value(
            serde_json::to_value(value)
                .map_err(|error| invalid_params_rpc_err(error.to_string()))?,
        )
        .map_err(|error| invalid_params_rpc_err(error.to_string()))?;
        let authority = signed
            .signature
            .recover_signer(&signed.inner.signature_hash())
            .ok();
        Ok(TempoAuthGas {
            nonce: signed.inner.nonce,
            is_keychain: signed.signature.as_keychain().is_some(),
            authority,
            delegate: Some(signed.inner.address),
            chain_id: Some(signed.inner.chain_id),
            signed_authorization: Some(signed),
            ..Default::default()
        })
    } else {
        Ok(TempoAuthGas {
            sig_type: value
                .sig_type
                .as_deref()
                .map(TempoSigType::parse)
                .transpose()
                .map_err(invalid_params_rpc_err)?
                .unwrap_or_default(),
            nonce: value.nonce.unwrap_or_default(),
            is_keychain: value.is_keychain,
            authority: value.authority,
            delegate: value.address,
            chain_id: value.chain_id,
            ..Default::default()
        })
    }
}

/// Recover from the original request, before shared simulation defaults change
/// its nonce, gas or fees. The resulting payer is reused by every execution path.
/// The caller fills a missing nonce from state first, as the official node does.
fn resolve_fee_payer(
    chain_id: u64,
    request: &CallRequest,
    te: &TempoCallExtension,
    auth_list: &[leafage_evm_chains::tempo::tx::TempoAuthGas],
    key_authorization: Option<&leafage_evm_chains::tempo::fee_payer::SignedKeyAuthorization>,
    hardfork: TempoHardfork,
) -> RpcResult<Option<alloy::primitives::Address>> {
    use leafage_evm_chains::tempo::fee_payer::{self as fp, Call};
    let Some(signature) = &te.fee_payer_signature else {
        return Ok(te.fee_payer);
    };
    let invalid_signature =
        || rpc_error_with_code(-32603, "Revm error: fee payer signature recovery failed");
    let nonce = request.nonce.ok_or_else(invalid_signature)?;
    let gas = request.gas.ok_or_else(invalid_signature)?;
    // The writer recovers the sponsor from the normalized fees, where a gas price
    // is two equal fee caps.
    let (max_fee, priority_fee) = match request.gas_price {
        Some(price) => (price, price),
        None => (
            request.max_fee_per_gas.ok_or_else(invalid_signature)?,
            request
                .max_priority_fee_per_gas
                .ok_or_else(invalid_signature)?,
        ),
    };
    let mut calls: Vec<Call> = te
        .tempo_calls
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|call| Call {
            to: call.to.and_then(|to| to.to().copied()),
            value: call.value.unwrap_or_default(),
            input: call.input.clone().into_input().unwrap_or_default(),
        })
        .collect();
    if let Some(to) = request.to {
        calls.push(Call {
            to: to.to().copied(),
            value: request.value.unwrap_or_default(),
            input: request.input.clone().into_input().unwrap_or_default(),
        });
    }
    if calls.is_empty() {
        return Err(invalid_signature());
    }
    // Gas-only legacy authorizations cannot represent signed transaction bytes.
    let signed_auths: Vec<_> = auth_list
        .iter()
        .map(|auth| {
            auth.signed_authorization
                .clone()
                .ok_or_else(invalid_signature)
        })
        .collect::<RpcResult<_>>()?;
    if te.key_authorization.is_some() && key_authorization.is_none() {
        return Err(invalid_signature());
    }
    let caller = request.from.unwrap_or_default();
    let payer = fp::recover_fee_payer(
        signature,
        request.chain_id.unwrap_or(chain_id),
        priority_fee,
        max_fee,
        gas,
        &calls,
        &request.access_list.clone().unwrap_or_default(),
        te.nonce_key.unwrap_or_default(),
        nonce,
        te.valid_before,
        te.valid_after,
        te.fee_token,
        caller,
        &signed_auths,
        key_authorization,
    )
    .ok_or_else(invalid_signature)?;
    if hardfork.is_t2() && payer == caller {
        return Err(rpc_error_with_code(
            -32603,
            "Revm error: fee payer cannot resolve to sender",
        ));
    }
    Ok(Some(payer))
}

/// The writer normalizes the original RPC fees before `build_aa` drops all
/// blob fields. They must not select a 4844 envelope or require an outer `to`.
fn normalize_aa_blob_fields(
    request: &mut alloy::rpc::types::TransactionRequest,
    basefee: u128,
) -> RpcResult<()> {
    let blob_fee = request.max_fee_per_blob_gas.is_some();
    let missing_hashes = || rpc_error_with_code(-32003, "blob transaction missing blob hashes");
    if request
        .blob_versioned_hashes
        .as_ref()
        .is_some_and(Vec::is_empty)
    {
        return Err(missing_hashes());
    }
    if let Some(price) = request.gas_price.take() {
        if blob_fee || request.has_eip1559_fields() {
            return Err(invalid_params_rpc_err("Invalid fee parameters"));
        }
        // AA represents a flat gas price with equal fee caps.
        request.max_fee_per_gas = Some(price);
        request.max_priority_fee_per_gas = Some(price);
    } else if blob_fee || request.has_eip1559_fields() {
        let tip = *request.max_priority_fee_per_gas.get_or_insert(0);
        if let Some(cap) = request.max_fee_per_gas {
            if (cap != 0 || tip != 0) && cap < basefee {
                return Err(rpc_error_with_code(
                    -32000,
                    "max fee per gas less than block base fee",
                ));
            }
            if tip > cap {
                return Err(rpc_error_with_code(
                    -32003,
                    "max priority fee per gas higher than max fee per gas",
                ));
            }
        } else {
            request.max_fee_per_gas = Some(basefee.saturating_add(tip));
        }
    }
    if blob_fee && request.blob_versioned_hashes.is_none() {
        return Err(missing_hashes());
    }
    request.max_fee_per_blob_gas = None;
    request.blob_versioned_hashes = None;
    request.sidecar = None;
    Ok(())
}

/// The cold account access of a fee payer, which T14 reads to check its root key.
const SPONSOR_ACCESS_GAS: u64 = 2_600;

fn reject_pending_sponsor(tx: &TempoTxEnv) -> HandlerResult<()> {
    if tx.pending_sponsor.is_some() && !tx.gas_estimation {
        return Err(TempoInvalidTransaction::FeePayerSignatureRecoveryFailed.into());
    }
    Ok(())
}

/// Registration happens before the first call frame, so its events are placed first
/// under the root trace, where the trace conversion reports them.
fn prepend_root_logs(
    arena: &mut evm2_inspectors::tracing::CallTraceArena,
    logs: Vec<alloy::primitives::Log>,
) {
    use evm2_inspectors::tracing::types::{CallLog, TraceMemberOrder};
    let Some(root) = arena.nodes_mut().first_mut() else {
        return;
    };
    let count = logs.len();
    if count == 0 {
        return;
    }
    for member in &mut root.ordering {
        if let TraceMemberOrder::Log(index) = member {
            *index += count;
        }
    }
    root.ordering
        .splice(0..0, (0..count).map(TraceMemberOrder::Log));
    root.logs.splice(0..0, logs.into_iter().map(CallLog::from));
}

impl<DB> EvmExecutor for TempoApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    type Types = TempoEvmTypes;
    type TransactionError = TempoInvalidTransaction;

    /// The hardfork comes from the block timestamp, not the configured spec.
    fn evm_config(&self, block_env: &BlockEnvExt) -> (Spec<Self>, ExecutionConfig<Self::Types>) {
        let spec = TempoHardfork::for_chain(
            self.evm_cfg.cfg.chain_id,
            block_env.timestamp.saturating_to(),
        );
        let mut version = leafage_evm_chains::tempo::gas_params::version(spec);
        self.cfg_for_call(block_env).apply(&mut version);
        (spec, ExecutionConfig::for_spec_and_version(spec, version))
    }

    fn tx_registry(&self, spec: Spec<Self>) -> TxRegistry<Self::Types, TxResult<Self::Types>> {
        tempo_tx_registry(spec)
    }

    fn precompiles(&self, spec: Spec<Self>) -> Box<dyn PrecompileProvider<Self::Types>> {
        Box::new(TempoPrecompiles::new(spec))
    }

    fn new_evm(&self, block_env: BlockEnvExt, db: impl DynDatabase + 'static) -> Evm<Self> {
        let (spec, config) = self.evm_config(&block_env);
        evm2::Evm::new_with_execution_config(
            config,
            spec,
            block_env.with_ext(Default::default()),
            self.tx_registry(spec),
            db,
            self.precompiles(spec),
        )
    }

    fn create_txn_env(
        &self,
        _block: &BlockInfo,
        mut request: CallRequest,
        evm: &mut Evm<Self>,
    ) -> RpcResult<Recovered<Tx<Self>>> {
        use alloy::primitives::TxKind;
        use leafage_evm_chains::tempo::tx::{
            TempoCall, TempoKeyAuthGas, TempoSigType, TempoTxFields,
        };
        let chain_id = self.evm_cfg.cfg.chain_id;

        let TempoCallParams {
            tx: mut te,
            configurable_account_simulation,
            key_authorization_simulation,
        } = request
            .other
            .deserialize_as()
            .map_err(|error| invalid_params_rpc_err(error.to_string()))?;

        // Reject ambiguous signed bytes before recovering the payer or filling defaults.
        // Like the official Call deserializer, inner calls take input over data unchecked.
        request
            .inner
            .input
            .unique_input()
            .map_err(|error| invalid_params_rpc_err(error.to_string()))?;

        // Extract Tempo-specific fields before consuming the request.
        let hardfork = TempoHardfork::for_chain(
            self.evm_cfg.cfg.chain_id,
            evm.block().timestamp.saturating_to(),
        );
        // v1.19 writer: a T14 estimate drops the placeholder of a sponsor not chosen yet
        // and reserves its account access instead.
        let pending_sponsor = (hardfork.is_t14()
            && te.fee_payer_signature
                == Some(alloy::primitives::Signature::new(
                    alloy::primitives::U256::ZERO,
                    alloy::primitives::U256::ZERO,
                    false,
                )))
        .then(|| {
            te.fee_payer_signature = None;
            leafage_evm_chains::tempo::tx::PendingSponsor {
                explicit_gas: request.gas.is_some(),
            }
        });
        let auth_list = te
            .tempo_authorization_list
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(parse_tempo_authorization)
            .collect::<RpcResult<Vec<_>>>()?;

        // Signed authorizations are checked by the handler, in the official order.
        // The Leafage-only signature-less gas shape never reaches that check.
        if te.key_authorization.as_ref().is_some_and(|authorization| {
            authorization.witness.is_some() && authorization.signature.is_none()
        }) && !hardfork.is_t5()
        {
            return Err(invalid_params_rpc_err(
                "key authorization witnesses are not active before T5",
            ));
        }

        // Unsigned eth_call-style requests execute with the current 2D state nonce,
        // including the temporary state left by earlier calls in a simulation sequence.
        // A sponsor signature binds the original nonce; preserve that signed path.
        // A missing nonce is filled from state before the sponsor is recovered, as
        // the official create_txn_env does (2D/expiring nonce, else account nonce).
        if let Some(nk) = te.nonce_key.filter(|nk| !nk.is_zero()) {
            if te.fee_payer_signature.is_none() || request.inner.nonce.is_none() {
                use leafage_evm_chains::tempo::precompile::storage_types::StorageKey;
                use leafage_evm_chains::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;
                let nonce = if nk == alloy::primitives::U256::MAX && hardfork.is_t1() {
                    0u64 // required before T12; unsigned requests keep 0 from T12
                } else {
                    let caller = request.inner.from.unwrap_or_default();
                    let slot = caller.mapping_slot(alloy::primitives::U256::ZERO);
                    let slot = nk.mapping_slot(slot);
                    evm.state_mut()
                        .storage_slot_untracked(&NONCE_PRECOMPILE_ADDRESS, &slot)
                        .map(|v| v.saturating_to::<u64>())
                        .map_err(|error| database_rpc_err(error.to_string()))?
                };
                request.inner.nonce = Some(nonce);
            }
        } else if te.fee_payer_signature.is_some() && request.inner.nonce.is_none() {
            let nonce = evm
                .read_account_info(&request.inner.from.unwrap_or_default())
                .map_err(|error| database_rpc_err(error.to_string()))?
                .map(|account| account.nonce)
                .unwrap_or_default();
            request.inner.nonce = Some(nonce);
        }
        let require_from = || {
            request
                .inner
                .from
                .filter(|from| !from.is_zero())
                .ok_or_else(|| {
                    invalid_params_rpc_err("configurable account simulation requires `from`")
                })
        };
        use leafage_evm_chains::tempo::tx::configurable::{decode_config, mock_quorum};
        let grant_mock = match (&key_authorization_simulation, &te.key_authorization) {
            (Some(witness), Some(_)) => Some(
                mock_quorum(witness, witness.signer.unwrap_or(require_from()?))
                    .map_err(invalid_params_rpc_err)?,
            ),
            (Some(witness), None) => {
                // The writer decodes this field on input but does not validate
                // the claimed approvals without an attached grant.
                decode_config(&witness.config).map_err(invalid_params_rpc_err)?;
                None
            }
            _ => None,
        };
        let signed_grant = te
            .key_authorization
            .as_ref()
            .map(|grant| parse_signed_key_authorization(grant, grant_mock))
            .transpose()
            .map_err(invalid_params_rpc_err)?
            .flatten();
        let configurable_signature = match &configurable_account_simulation {
            Some(witness) => {
                let parent = require_from()?;
                if te.key_id == Some(parent) {
                    return Err(invalid_params_rpc_err(
                        "a configurable delegate cannot be its own parent",
                    ));
                }
                let role = te.key_id.unwrap_or(parent);
                if witness.signer.is_some_and(|a| a != role) {
                    return Err(invalid_params_rpc_err(
                        "configurable account simulation signer does not match the role account",
                    ));
                }
                Some(mock_quorum(witness, role).map_err(invalid_params_rpc_err)?)
            }
            None if te
                .key_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("configurableAccount")) =>
            {
                return Err(invalid_params_rpc_err(
                    "configurable account simulation requires a configuration witness",
                ));
            }
            None => None,
        };
        let fee_payer = resolve_fee_payer(
            chain_id,
            &request,
            &te,
            &auth_list,
            signed_grant.as_ref(),
            hardfork,
        )?;

        let tempo_calls = te.tempo_calls;
        let nonce_key = te.nonce_key;
        let key_type = te.key_type;
        let key_data = te.key_data;
        let key_id = te.key_id;
        let key_authorization = te.key_authorization;
        let tempo_authorization_list = te.tempo_authorization_list;
        let fee_token = te.fee_token;
        let valid_after = te.valid_after;
        let valid_before = te.valid_before;

        // For 2D-nonce AA (nonceKey > 0) the request/auto-filled nonce — not the
        // account's protocol nonce — drives TIP-1000 gas: a nonce of 0 adds the
        // 250k new_account_cost. The shared create_mainnet_txn_env deliberately
        // reads the DB nonce (so the other chains' simulate/trace RPCs keep
        // matching on-chain account state and don't spuriously fail the nonce
        // check); re-apply the AA nonce to the TxEnv here. The protocol nonce
        // check is bypassed for nonceKey > 0 in pre_execution, so a request nonce
        // that differs from the account nonce won't trip NonceTooLow/High.
        let aa_nonce = nonce_key.filter(|nk| !nk.is_zero()).and(request.inner.nonce);

        // Match TempoTransactionRequest::has_aa_fields, including fields that
        // can select AA without an explicit calls list or nonce key.
        let has_aa_fields = tempo_calls.as_ref().is_some_and(|c| !c.is_empty())
            || tempo_authorization_list
                .as_ref()
                .is_some_and(|l| !l.is_empty())
            || nonce_key.is_some()
            || key_authorization.is_some()
            || key_authorization_simulation.is_some()
            || configurable_signature.is_some()
            || key_id.is_some()
            || key_type.is_some()
            || key_data.is_some()
            || fee_token.is_some()
            || fee_payer.is_some()
            || te.fee_payer_signature.is_some()
            || valid_after.is_some()
            || valid_before.is_some();

        // reth prices calls and limits estimates using the request before
        // normalization, even when a blob fee causes it to fill an execution cap.
        let implicit_execution_fee = request.max_fee_per_blob_gas.is_some()
            && request.gas_price.is_none()
            && !request.has_eip1559_fields();
        // A standard request with blob data is a 4844 transaction, which Tempo does
        // not support (writer: `TempoTxEnv::from_recovered_eth`).
        let standard_blob_request = !has_aa_fields
            && request.inner.authorization_list.is_none()
            && request.inner.has_eip4844_blob_data();
        let explicit_gas = request.gas.is_some();
        if has_aa_fields {
            // Writer's build_aa only uses aaAuthorizationList.
            request.inner.authorization_list = None;
            if request.has_eip4844_fields() {
                normalize_aa_blob_fields(&mut request.inner, evm.block().basefee.saturating_to())?;
            }
        }

        // Build the standard envelope.
        let (base, caller) =
            create_mainnet_txn_env(&self.evm_cfg.cfg, request, evm, chain_id)?.into_parts();
        if standard_blob_request {
            return Err(rpc_error_with_code(-32603, "EIP-4844 transactions"));
        }

        let tempo_fields = if has_aa_fields {
            // Parse signature type.
            let sig_type = key_type
                .as_deref()
                .map(TempoSigType::parse)
                .transpose()
                .map_err(invalid_params_rpc_err)?
                .unwrap_or_default();

            // WebAuthn data size for calldata gas.
            let webauthn_data_size = if sig_type == TempoSigType::WebAuthn {
                parse_webauthn_size(key_data.as_ref())
            } else {
                0
            };

            // Key authorization gas info. `scope_counts` is derived from the
            // TIP-1011 `allowedCalls` list on the wire if present; otherwise
            // ScopeCounts::default() (has_allowed_calls = false) and the gas
            // formula's pre-T3 branch fires.
            let key_auth = key_authorization
                .map(|ka| {
                    let signed_authorization = signed_grant;
                    let legacy_sig_type = ka
                        .sig_type
                        .as_deref()
                        .map(TempoSigType::parse)
                        .transpose()
                        .map_err(invalid_params_rpc_err)?
                        .unwrap_or_default();
                    let authorization_sig_type = signed_authorization
                        .as_ref()
                        .map(|authorization| {
                            tempo_sig_type_from_authorization(
                                authorization.signature.signature_type(),
                            )
                        })
                        .unwrap_or(legacy_sig_type);
                    Ok::<_, jsonrpsee::types::error::ErrorObject<'static>>(TempoKeyAuthGas {
                        sig_type: authorization_sig_type,
                        num_limits: ka
                            .limits
                            .as_ref()
                            .map_or(ka.num_limits, |limits| limits.len() as u32),
                        scope_counts: derive_scope_counts(ka.allowed_calls.as_deref()),
                        has_witness: ka.witness.is_some(),
                        is_admin: ka.is_admin,
                        signed_authorization,
                    })
                })
                .transpose()?;

            // Build AA calls from `tempo_calls` + the outer to/value/input (same as writer).
            let mut aa_calls: Vec<TempoCall> = tempo_calls
                .unwrap_or_default()
                .into_iter()
                .map(|c| TempoCall {
                    to: c.to.unwrap_or(TxKind::Create),
                    value: c.value.unwrap_or_default(),
                    input: c.input.into_input().unwrap_or_default(),
                })
                .collect();

            // Writer appends outer to/value/input as the last call (compat.rs:158-163).
            if let Some(to) = base.to() {
                aa_calls.push(TempoCall {
                    to: TxKind::Call(to),
                    value: base.value(),
                    input: base.input().clone(),
                });
            }

            Some(TempoTxFields {
                aa_calls,
                nonce_key: nonce_key.unwrap_or_default(),
                sig_type: if configurable_signature.is_some() {
                    TempoSigType::ConfigurableAccount
                } else {
                    sig_type
                },
                configurable_signature,
                has_fee_payer_signature: te.fee_payer_signature.is_some(),
                implicit_execution_fee,
                is_keychain: key_id.is_some(),
                webauthn_data_size,
                key_auth,
                auth_list,
                key_id,
                fee_token,
                fee_payer,
                valid_after,
                valid_before,
            })
        } else {
            None
        };

        let mut tx = TempoTxEnv {
            caller,
            base,
            tempo_fields,
            tx_hash: alloy::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: Some(
                leafage_evm_chains::tempo::tx::RPC_SIMULATION_UNIQUE_TX_IDENTIFIER,
            ),
            gas_estimation: false,
            pending_sponsor,
        };
        if let Some(nonce) = aa_nonce {
            tx.set_nonce(nonce);
        }
        // reth's eth_call: without a gas limit, a priced call may use only the gas its
        // fee payer can afford, up to the block gas limit.
        if !explicit_gas && !Self::is_zero_priced_call(evm.block(), &tx) {
            let cap = self
                .payer_gas_allowance(&tx, evm)?
                .min(evm.block().gas_limit.saturating_to());
            if cap < tx.gas_limit() {
                tx.set_gas_limit(cap);
            }
        }
        Ok(Recovered::new_unchecked(tx, caller))
    }

    fn transact(
        &self,
        evm: &mut Evm<Self>,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<TxResult<Self::Types>> {
        reject_pending_sponsor(&tx)?;
        let block = *evm.block();
        evm.set_block(Self::block_env_for_call(&block, &tx));
        let res = evm.call_tx(&tx);
        evm.set_block(block);
        res
    }

    fn inspect_tx_commit<R, F>(
        &self,
        evm: &mut Evm<Self>,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Recovered<Tx<Self>>,
    ) -> HandlerResult<(TxResult<Self::Types>, R)>
    where
        F: FnOnce(TracingInspector) -> R,
    {
        let mut inspector = TracingInspector::new(inspector_cfg);
        let is_aa = tx.tempo_fields.is_some();
        let caller = tx.caller;
        reject_pending_sponsor(&tx)?;
        let block = *evm.block();
        evm.set_block(Self::block_env_for_call(&block, &tx));
        let res = evm
            .transact_with_inspector(&tx, &mut inspector)
            .map(|executed| executed.commit());
        evm.set_block(block);
        let res = res?;
        prepend_root_logs(
            inspector.traces_mut(),
            evm.ext().registration_logs.clone(),
        );
        if is_aa {
            // AA subcalls start below the batch checkpoint, leaving a synthetic
            // inspector root whose caller is not initialized by a call hook.
            inspector.set_transaction_caller(caller);
            // The batch calls are the transaction's own calls, so builders must
            // keep them even when they target a precompile.
            let arena = inspector.traces_mut().nodes_mut();
            let calls = arena.first().map(|root| root.children.clone());
            for call in calls.unwrap_or_default() {
                arena[call].trace.maybe_precompile = Some(false);
            }
        }
        Ok((res, inspector_collect(inspector)))
    }
}

impl<DB> GasFeeHandler for TempoApiImpl<DB>
where
    DB: Sync + Send + 'static,
{
    fn consensus_tx_gas_limit_cap(&self, _spec: Spec<Self>, block_env: &BlockEnvExt) -> u64 {
        TempoHardfork::for_chain(
            self.evm_cfg.cfg.chain_id,
            block_env.timestamp.saturating_to(),
        )
        .as_official()
        .tx_gas_limit_cap()
        .unwrap_or(u64::MAX)
    }

    /// The sponsor access reserved by a T14 estimate, added to the final result.
    fn estimate_l1_overhead(
        &self,
        _block: &BlockInfo,
        tx: Recovered<Tx<Self>>,
        _evm: &mut Evm<Self>,
    ) -> u64 {
        tx.pending_sponsor.map_or(0, |_| SPONSOR_ACCESS_GAS)
    }

    fn virtual_balance(&self) -> Option<alloy::primitives::U256> {
        Some(leafage_evm_chains::tempo::VIRTUAL_BALANCE)
    }

    fn gas_allowance(
        &self,
        request: &CallRequest,
        tx: &Recovered<Tx<Self>>,
        evm: &mut Evm<Self>,
    ) -> RpcResult<u64> {
        if tx.tempo_fields.is_some()
            && request.has_eip4844_fields()
            && Self::is_zero_priced_call(evm.block(), tx)
        {
            return Ok(u64::MAX);
        }
        self.payer_gas_allowance(tx, evm)
    }
}

impl TxSetter for TempoTxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        TempoTxEnv::set_gas_limit(self, gas_limit);
    }

    fn set_gas_estimation(&mut self) {
        self.gas_estimation = true;
        // A request gas limit bounds the estimate including the reserved access.
        if self
            .pending_sponsor
            .is_some_and(|sponsor| sponsor.explicit_gas)
        {
            TempoTxEnv::set_gas_limit(self, self.gas_limit().saturating_sub(SPONSOR_ACCESS_GAS));
        }
    }

    fn set_stateful_simulation_context(
        &mut self,
        block_hash: leafage_evm_types::H256,
        index: u64,
    ) {
        TempoTxEnv::set_stateful_simulation_context(self, block_hash, index);
    }
}

impl<DB> ApiCore for TempoApiImpl<DB> where DB: Sync + Send + 'static {}

/// Parse WebAuthn data size from `key_data`.
/// Mirrors Tempo writer: `create_mock_primitive_signature` in compat.rs.
/// Format: 1/2/4 bytes BE integer, default 800, clamped to [87, 8192].
fn parse_webauthn_size(key_data: Option<&alloy::primitives::Bytes>) -> usize {
    const MIN_WEBAUTHN_SIZE: usize = 87;
    const DEFAULT_WEBAUTHN_SIZE: usize = 800;
    const MAX_WEBAUTHN_SIZE: usize = 8192;

    let size = if let Some(data) = key_data {
        match data.len() {
            1 => data[0] as usize,
            2 => u16::from_be_bytes([data[0], data[1]]) as usize,
            4 => u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize,
            _ => DEFAULT_WEBAUTHN_SIZE,
        }
    } else {
        DEFAULT_WEBAUTHN_SIZE
    };
    size.clamp(MIN_WEBAUTHN_SIZE, MAX_WEBAUTHN_SIZE)
}

#[cfg(test)]
#[path = "estimate_request_tests.rs"]
mod estimate_request_tests;

#[cfg(test)]
#[path = "signed_request_tests.rs"]
mod signed_request_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api_impl::evm2::core::Tx;
    use evm2::evm::{EmptyDB, InMemoryDB};
    use evm2::EvmFeatures;

    pub(super) fn review_api() -> TempoApiImpl<()> {
        let cfg = ChainCfg {
            spec: TempoHardfork::T10,
            chain_id: 4217,
            tx_gas_limit_cap: None,
            enabled_features: EvmFeatures::empty(),
            disabled_features: EvmFeatures::BALANCE_CHECK | EvmFeatures::BASE_FEE_CHECK,
            max_code_size: None,
            max_initcode_size: None,
            max_blobs_per_tx: None,
        };
        ApiImpl::new(
            (),
            cfg,
            None,
            None,
            None,
            None,
            true,
            false,
            String::new(),
            0,
            None,
            None,
            None,
        )
    }

    /// `create_txn_env` over `db` at `block`.
    pub(super) fn create_tx<E: EvmExecutor>(
        api: &E,
        block: &BlockEnvExt,
        request: CallRequest,
        db: impl DynDatabase + 'static,
    ) -> RpcResult<Recovered<Tx<E>>> {
        api.create_txn_env(&Default::default(), request, &mut api.new_evm(*block, db))
    }

    /// `transact` over `db` at `block`.
    pub(super) fn transact_at<E: EvmExecutor>(
        api: &E,
        block: &BlockEnvExt,
        db: impl DynDatabase + 'static,
        tx: Recovered<Tx<E>>,
    ) -> HandlerResult<TxResult<E::Types>> {
        api.transact(&mut api.new_evm(*block, db), tx)
    }

    /// `inspect_tx_commit` over `db` at `block`.
    pub(super) fn inspect_at<E: EvmExecutor, R>(
        api: &E,
        block: &BlockEnvExt,
        db: impl DynDatabase + 'static,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: impl FnOnce(TracingInspector) -> R,
        tx: Recovered<Tx<E>>,
    ) -> HandlerResult<(TxResult<E::Types>, R)> {
        let mut evm = api.new_evm(*block, db);
        api.inspect_tx_commit(&mut evm, inspector_cfg, inspector_collect, tx)
    }

    /// `gas_allowance` over `db` at `block`.
    pub(super) fn gas_allowance_at<E: GasFeeHandler>(
        api: &E,
        block: &BlockEnvExt,
        db: impl DynDatabase + 'static,
        request: &CallRequest,
        tx: &Recovered<Tx<E>>,
    ) -> RpcResult<u64> {
        api.gas_allowance(request, tx, &mut api.new_evm(*block, db))
    }

    /// Writes the state `evm` committed back to `db`.
    pub(super) fn commit_into<T: evm2::EvmTypes>(db: &mut InMemoryDB, evm: &evm2::Evm<'_, T>) {
        let cache = &evm.overlay_db().cache;
        for (address, info) in &cache.accounts {
            if let Some(info) = info {
                let mut info = info.clone();
                info.code = cache.contracts.get(&info.code_hash).cloned();
                db.insert_account_info(address, info);
            }
        }
        for (address, storage) in &cache.storage {
            for (key, value) in storage.slots.iter() {
                db.insert_account_storage(address, key, value);
            }
        }
    }

    fn review_request(field: &str, value: serde_json::Value) -> CallRequest {
        let mut json = serde_json::json!({
            "from": "0x1111111111111111111111111111111111111111",
            "to": "0x1111111111111111111111111111111111111112",
            "gas": "0xf4240"
        });
        json[field] = value;
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn review_signed_aa_authorization_executes_delegate() {
        use alloy::primitives::{address, bytes, U256};
        use evm2::{bytecode::Bytecode, evm::InMemoryDB, AccountInfo};
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            ..Default::default()
        };
        let authority = address!("6008858e353d5cdf21b8ae9b6bf248630db38445");
        let delegate = address!("1111111111111111111111111111111111111112");
        for nonce in [serde_json::json!("0x0"), serde_json::json!(0)] {
            let request: CallRequest = serde_json::from_value(serde_json::json!({
                "from":"0x1111111111111111111111111111111111111111",
                "to":authority,"gas":"0x1e8480",
                "aaAuthorizationList":[{
                    "chainId":"0x0","address":delegate,"nonce":nonce,
                    "signature":{"type":"secp256k1","r":"0x1","s":"0x1","yParity":"0x0"}
                }]
            }))
            .unwrap();
            let mut db = InMemoryDB::default();
            let code = Bytecode::new_legacy(bytes!("602a60005260206000f3"));
            db.insert_account_info(
                &delegate,
                AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
            );
            let tx = create_tx(&api, &block, request, db.clone()).unwrap();
            let result = transact_at(&api, &block, db.clone(), tx).unwrap();
            assert!(result.is_success());
            assert_eq!(
                result.output.as_ref(),
                U256::from(42).to_be_bytes::<32>()
            );
        }
    }

    /// L-6: writer rejects a T3+ access-key call whose first call is CREATE with
    /// -32603 "Revm error: access-key transactions cannot use CREATE as the first call".
    #[test]
    fn review_access_key_create_first_call_returns_official_error() {
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            ..Default::default()
        };
        let request: CallRequest = serde_json::from_value(serde_json::json!({
            "from":"0x1111111111111111111111111111111111111111","gas":"0xf4240",
            "keyId":"0x1111111111111111111111111111111111111112",
            "calls":[{"data":"0x00"}]
        }))
        .unwrap();
        let db = EmptyDB::default();
        let tx = create_tx(&api, &block, request, db).unwrap();
        let error = api.rpc_error(&transact_at(&api, &block, db, tx).unwrap_err());
        assert_eq!(error.code(), -32603, "{error:?}");
        assert_eq!(
            error.message(),
            "Revm error: access-key transactions cannot use CREATE as the first call"
        );
    }

    #[test]
    fn review_invalid_fee_payer_signature_is_rejected() {
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            ..Default::default()
        };
        let request = review_request(
            "feePayerSignature",
            serde_json::json!({
                "r":"0x0","s":"0x0","yParity":"0x0"
            }),
        );
        assert!(create_tx(&api, &block, request, EmptyDB::default()).is_err());
    }

    #[test]
    fn review_single_field_requests_preserve_aa_semantics() {
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            ..Default::default()
        };
        for (field, value) in [
            ("keyType", serde_json::json!("p256")),
            ("keyData", serde_json::json!("0x01")),
            (
                "feeToken",
                serde_json::json!("0x20c0000000000000000000000000000000000000"),
            ),
            (
                "feePayer",
                serde_json::json!("0x1111111111111111111111111111111111111113"),
            ),
            ("validAfter", serde_json::json!(1)),
            ("validBefore", serde_json::json!(1_888_743_086u64)),
        ] {
            let tx = create_tx(
                &api,
                &block,
                review_request(field, value),
                EmptyDB::default(),
            )
            .unwrap();
            assert!(tx.tempo_fields.is_some(), "{field} must select AA");
            assert_eq!(tx.tempo_fields.as_ref().unwrap().aa_calls.len(), 1);
            if field == "keyType" {
                let result = transact_at(&api, &block, EmptyDB::default(), tx).unwrap();
                assert!(result.is_success());
                assert_eq!(result.tx_gas_used(), 276_000);
            }
        }
        for (field, value, expected) in [
            (
                "validAfter",
                serde_json::json!("0xffffffffff"),
                "not yet valid",
            ),
            ("validBefore", serde_json::json!("0x1"), "expired"),
        ] {
            let tx = create_tx(
                &api,
                &block,
                review_request(field, value),
                EmptyDB::default(),
            )
            .unwrap();
            let error = transact_at(&api, &block, EmptyDB::default(), tx).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let token = "0x1111111111111111111111111111111111111112";
        let tx = create_tx(
            &api,
            &block,
            review_request("feeToken", serde_json::json!(token)),
            EmptyDB::default(),
        )
        .unwrap();
        let error = api.rpc_error(&transact_at(&api, &block, EmptyDB::default(), tx).unwrap_err());
        assert_eq!(error.code(), -32003);
        let data: serde_json::Value = serde_json::from_str(error.data().unwrap().get()).unwrap();
        assert_eq!(
            data,
            serde_json::json!({"name":"FeeTokenNotTip20Error", "token":token})
        );
    }

    #[test]
    fn inner_call_input_takes_precedence_over_data() {
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            ..Default::default()
        };
        let call = serde_json::json!([{
            "to":"0x1111111111111111111111111111111111111113","data":"0xaaaa","input":"0xbbbb"
        }]);
        let tx = create_tx(
            &api,
            &block,
            review_request("calls", call),
            EmptyDB::default(),
        )
        .unwrap();
        let aa_calls = &tx.tempo_fields.as_ref().unwrap().aa_calls;
        assert_eq!(aa_calls[0].input.as_ref(), [0xbb, 0xbb]);

        // Only the outer request rejects conflicting input and data.
        let mut outer = review_request("data", serde_json::json!("0xaaaa"));
        outer.input.input = Some(alloy::primitives::bytes!("bbbb"));
        let error = create_tx(&api, &block, outer, EmptyDB::default()).unwrap_err();
        assert_eq!(error.code(), -32602);
    }

    #[test]
    fn standard_authorization_only_applies_to_non_aa_requests() {
        use alloy::eips::eip7702::{Authorization, SignedAuthorization};
        use alloy::primitives::{bytes, Address, U256};
        use evm2::{bytecode::Bytecode, evm::InMemoryDB, AccountInfo};

        let api = review_api();
        let block = BlockEnvExt {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: U256::from(100_000_000u64),
            ..Default::default()
        };
        let delegate = Address::repeat_byte(0x12);
        let signed = SignedAuthorization::new_unchecked(
            Authorization {
                chain_id: U256::ZERO,
                address: delegate,
                nonce: 0,
            },
            0,
            U256::ONE,
            U256::ONE,
        );
        let authority = signed.recover_authority().unwrap();
        let mut db = InMemoryDB::default();
        let code = Bytecode::new_legacy(bytes!("602a60005260206000f3"));
        db.insert_account_info(
            &delegate,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
        );

        let standard = review_request("to", serde_json::json!(authority));
        let mut outer = review_request("nonceKey", serde_json::json!("0x0"));
        outer.inner.to = standard.inner.to;
        let mut calls = review_request("calls", serde_json::json!([{"to": authority}]));
        calls.inner.to = None;
        for (mut request, aa) in [(standard, false), (calls, true), (outer, true)] {
            request.inner.authorization_list = Some(vec![signed.clone()]);
            let tx = create_tx(&api, &block, request, db.clone()).unwrap();
            assert_eq!(tx.base.as_eip7702().is_none(), aa);
            if aa {
                assert_eq!(tx.tempo_fields.as_ref().unwrap().aa_calls.len(), 1);
            }
            let result = transact_at(&api, &block, db.clone(), tx).unwrap();
            assert!(result.is_success());
            if aa {
                assert!(result.output.is_empty());
            } else {
                assert_eq!(result.output.as_ref(), U256::from(42).to_be_bytes::<32>());
            }
        }
    }

    #[test]
    fn aa_blob_fields_do_not_select_a_blob_transaction() {
        use alloy::primitives::{bytes, Address, B256, U256};
        use evm2::{bytecode::Bytecode, AccountInfo};

        let api = review_api();
        let block = BlockEnvExt {
            timestamp: U256::from(1_796_742_001u64),
            gas_limit: U256::from(100_000_000u64),
            ..Default::default()
        };
        let target = Address::repeat_byte(0x33);
        let mut db = InMemoryDB::default();
        // Return BLOBHASH(0). The AA envelope carries no blob hashes.
        let code = Bytecode::new_legacy(bytes!("5f495f5260205ff3"));
        db.insert_account_info(
            &target,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
        );
        let mut calls = review_request("calls", serde_json::json!([{"to": target}]));
        calls.inner.to = None;
        let mut outer = review_request("nonceKey", serde_json::json!("0x0"));
        outer.inner.to = Some(target.into());
        let mut sidecar = calls.clone();
        sidecar.inner.sidecar = Some(Default::default());
        for request in [&mut calls, &mut outer] {
            request.inner.max_fee_per_blob_gas = Some(10);
            request.inner.blob_versioned_hashes = Some(vec![B256::repeat_byte(1)]);
        }
        for request in [calls, outer, sidecar] {
            let tx = create_tx(&api, &block, request, db.clone()).unwrap();
            assert_eq!(tx.tempo_fields.as_ref().unwrap().aa_calls.len(), 1);
            assert_eq!(tx.max_fee_per_blob_gas(), None);
            assert_eq!(tx.blob_versioned_hashes(), None);
            let result = transact_at(&api, &block, db.clone(), tx).unwrap();
            assert!(result.is_success());
            assert_eq!(result.output.as_ref(), &[0u8; 32]);
        }

        // A standard request with blob hashes is a 4844 transaction, with or
        // without a blob fee, and Tempo rejects it.
        for fee in [Some(10), None] {
            let mut standard = review_request("to", serde_json::json!(target));
            standard.inner.max_fee_per_blob_gas = fee;
            standard.inner.blob_versioned_hashes = Some(vec![B256::repeat_byte(1)]);
            let error = create_tx(&api, &block, standard, db.clone()).unwrap_err();
            assert_eq!(error.message(), "EIP-4844 transactions");
        }
    }

    #[test]
    fn aa_blob_fields_are_checked_before_they_are_discarded() {
        use alloy::primitives::B256;

        let api = review_api();
        let block = BlockEnvExt {
            basefee: alloy::primitives::U256::from(5),
            ..Default::default()
        };
        let build = |request| create_tx(&api, &block, request, EmptyDB::default());
        let mut request = review_request("nonceKey", serde_json::json!("0x0"));
        for (fee, hashes) in [
            (Some(0), None),
            (Some(10), Some(vec![])),
            (None, Some(vec![])),
        ] {
            request.inner.max_fee_per_blob_gas = fee;
            request.inner.blob_versioned_hashes = hashes;
            let error = build(request.clone()).unwrap_err();
            assert_eq!(error.code(), -32003);
            assert_eq!(error.message(), "blob transaction missing blob hashes");
        }

        request.inner.blob_versioned_hashes = Some(vec![B256::repeat_byte(1)]);
        request.inner.gas_price = Some(7);
        let tx = build(request.clone()).unwrap();
        assert_eq!(tx.max_fee_per_gas(), 7);
        assert_eq!(tx.max_priority_fee_per_gas(), Some(7));
        request.inner.max_fee_per_blob_gas = Some(0);
        assert_eq!(build(request.clone()).unwrap_err().code(), -32602);

        request.inner.gas_price = None;
        request.inner.max_priority_fee_per_gas = Some(2);
        let tx = build(request.clone()).unwrap();
        assert_eq!(tx.max_fee_per_gas(), 7);
        assert_eq!(tx.max_priority_fee_per_gas(), Some(2));
        request.inner.max_fee_per_gas = Some(4);
        assert_eq!(build(request.clone()).unwrap_err().code(), -32000);
        request.inner.max_fee_per_gas = Some(5);
        request.inner.max_priority_fee_per_gas = Some(6);
        assert_eq!(build(request).unwrap_err().code(), -32003);
    }

    #[test]
    fn aa_trace_keeps_batch_calls_to_precompiles() {
        use alloy::primitives::{address, bytes, U256};
        use evm2::{bytecode::Bytecode, evm::InMemoryDB, AccountInfo};
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            ..Default::default()
        };
        let contract = address!("1111111111111111111111111111111111111113");
        let mut db = InMemoryDB::default();
        // STATICCALL the identity precompile with no data, then STOP.
        let code = Bytecode::new_legacy(bytes!("600060006000600060045afa00"));
        db.insert_account_info(
            &contract,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
        );
        let calls = serde_json::json!([
            {"to": "0x0000000000000000000000000000000000000004", "input": "0x1234"},
            {"to": contract},
        ]);
        let mut request = review_request("calls", calls);
        request.inner.to = None;
        let tx = create_tx(&api, &block, request, db.clone()).unwrap();
        let (result, arena) = inspect_at(
            &api,
            &block,
            db,
            TracingInspectorConfig::default_parity(),
            TracingInspector::into_traces,
            tx,
        )
        .unwrap();
        assert!(result.is_success(), "{result:?}");
        let nodes = arena.nodes();
        let calls: Vec<_> = nodes[0].children.iter().map(|&i| &nodes[i]).collect();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| !call.is_precompile()));
        // A precompile call made by a contract is still left out.
        let nested = &nodes[calls[1].children[0]];
        assert!(nested.is_precompile());
    }

    /// A block at base fee 600 where `target` runs `code`, and the caller pays
    /// fees in pathUSD with `balance`.
    fn priced_block(
        code: alloy::primitives::Bytes,
        balance: alloy::primitives::U256,
    ) -> (BlockEnvExt, InMemoryDB) {
        use alloy::primitives::{address, bytes, U256};
        use evm2::{bytecode::Bytecode, AccountInfo};
        use leafage_evm_chains::tempo::precompile::storage_types::StorageKey;
        let block = BlockEnvExt {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: U256::from(100_000_000u64),
            basefee: U256::from(600u64),
            ..Default::default()
        };
        let mut db = InMemoryDB::default();
        let code = Bytecode::new_legacy(code);
        db.insert_account_info(
            &address!("1111111111111111111111111111111111111112"),
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
        );
        let token = address!("20c0000000000000000000000000000000000000");
        let marker = Bytecode::new_legacy(bytes!("ef"));
        db.insert_account_info(
            &token,
            AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), Some(marker)),
        );
        let mut currency = [0u8; 32];
        currency[..3].copy_from_slice(b"USD");
        currency[31] = 6;
        db.insert_account_storage(&token, &U256::from(4), &U256::from_be_bytes(currency));
        let caller = address!("1111111111111111111111111111111111111111");
        db.insert_account_storage(&token, &caller.mapping_slot(U256::from(9)), &balance);
        (block, db)
    }

    /// Standard and AA requests are priced as reth's eth_call: the tip defaults
    /// to zero, the price is `min(maxFeePerGas, baseFee + tip)`, and a nonzero
    /// fee cap below the base fee is rejected.
    #[test]
    fn requests_are_priced_like_reth() {
        use alloy::primitives::{bytes, U256};
        let api = review_api();
        // GASPRICE PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN
        let (block, db) = priced_block(bytes!("3a60005260206000f3"), U256::MAX >> 1);
        for aa in [false, true] {
            for (fees, price) in [
                (serde_json::json!({"maxFeePerGas": "0x7d0"}), Some(600u64)),
                (
                    serde_json::json!({"maxPriorityFeePerGas": "0x3e8"}),
                    Some(1_600),
                ),
                (
                    serde_json::json!({"maxFeePerGas": "0x7d0", "maxPriorityFeePerGas": "0x3e8"}),
                    Some(1_600),
                ),
                (serde_json::json!({"gasPrice": "0x3e8"}), Some(1_000)),
                (serde_json::json!({}), Some(0)),
                (serde_json::json!({"maxFeePerGas": "0x1"}), None),
            ] {
                let mut request = review_request("value", serde_json::json!("0x0"));
                if aa {
                    request = review_request("nonceKey", serde_json::json!("0x0"));
                }
                for (field, value) in fees.as_object().unwrap() {
                    let mut json = serde_json::to_value(&request).unwrap();
                    json[field] = value.clone();
                    request = serde_json::from_value(json).unwrap();
                }
                let tx = create_tx(&api, &block, request, db.clone());
                let Some(price) = price else {
                    let error = tx.unwrap_err();
                    assert!(
                        error.message().contains("base fee"),
                        "aa={aa} {fees}: {error:?}"
                    );
                    continue;
                };
                let result = transact_at(&api, &block, db.clone(), tx.unwrap()).unwrap();
                assert_eq!(
                    result.output.as_ref(),
                    U256::from(price).to_be_bytes::<32>(),
                    "aa={aa} {fees}"
                );
            }
        }
    }

    /// A request without a gas limit may use only the gas its fee payer can
    /// afford; an explicit gas limit is kept, and the fee check then fails as in
    /// the writer. An unreadable balance is a database error.
    #[test]
    fn default_gas_is_limited_by_the_payer_balance() {
        use alloy::primitives::{bytes, U256};
        let api = review_api();
        // 300_000 pathUSD units pay 300_000 gas at a price of 10^12. From T13 a
        // fallback fee token must cover the fee even with the balance check off.
        let (block, db) = priced_block(bytes!("00"), U256::from(300_000));
        let block = BlockEnvExt {
            timestamp: U256::from(1_793_718_000u64),
            ..block
        };
        let mut request = review_request("gasPrice", serde_json::json!("0xe8d4a51000"));
        let tx = create_tx(&api, &block, request.clone(), db.clone()).unwrap();
        assert_eq!(tx.gas_limit(), 1_000_000);
        request.inner.gas = None;
        let tx = create_tx(&api, &block, request.clone(), db.clone()).unwrap();
        assert_eq!(tx.gas_limit(), 300_000);
        assert!(transact_at(&api, &block, db.clone(), tx)
            .unwrap()
            .is_success());

        // A free request keeps the RPC gas cap.
        let free = review_request("value", serde_json::json!("0x0"));
        let mut free_no_gas = free.clone();
        free_no_gas.inner.gas = None;
        let tx = create_tx(&api, &block, free_no_gas, db.clone()).unwrap();
        assert!(tx.gas_limit() > 300_000);

        let tx = create_tx(
            &api,
            &block,
            review_request("gasPrice", serde_json::json!("0xe8d4a51000")),
            db.clone(),
        )
        .unwrap();
        let error = transact_at(&api, &block, db.clone(), tx).unwrap_err();
        assert!(
            matches!(
                error,
                evm2::registry::HandlerError::InsufficientFunds { .. }
            ),
            "{error:?}"
        );

        let error = create_tx(&api, &block, request, FailingStorage(db)).unwrap_err();
        assert_eq!(
            error.code(),
            DebankErrorCode::DataBaseFailed as i32,
            "{error:?}"
        );
    }

    /// Fails every storage read.
    #[derive(Debug, Clone)]
    struct FailingStorage(InMemoryDB);

    impl DynDatabase for FailingStorage {
        fn get_account(
            &mut self,
            address: &alloy::primitives::Address,
        ) -> evm2::evm::DbResult<Option<evm2::AccountInfo>> {
            self.0.get_account(address)
        }
        fn get_code_by_hash(
            &mut self,
            hash: &alloy::primitives::B256,
        ) -> evm2::evm::DbResult<evm2::bytecode::Bytecode> {
            self.0.get_code_by_hash(hash)
        }
        fn get_storage(
            &mut self,
            _address: &alloy::primitives::Address,
            _slot: &alloy::primitives::U256,
        ) -> evm2::evm::DbResult<alloy::primitives::U256> {
            Err(evm2::DatabaseError::new(std::fmt::Error, true))
        }
        fn get_block_hash(
            &mut self,
            number: &alloy::primitives::U256,
        ) -> evm2::evm::DbResult<alloy::primitives::B256> {
            self.0.get_block_hash(number)
        }
    }

    /// A nonce key with the reserved subblock prefix is rejected in every fork;
    /// the same byte elsewhere in the key is an ordinary key.
    #[test]
    fn subblock_nonce_keys_are_rejected() {
        use alloy::primitives::{bytes, U256};
        let api = review_api();
        let (block, db) = priced_block(bytes!("00"), U256::ZERO);
        let subblock = format!("0x5b{}", "00".repeat(31));
        let request = review_request("nonceKey", serde_json::json!(subblock));
        let tx = create_tx(&api, &block, request, db.clone()).unwrap();
        let error = transact_at(&api, &block, db.clone(), tx).unwrap_err();
        assert_eq!(
            error.external_ref::<TempoInvalidTransaction>(),
            Some(&TempoInvalidTransaction::SubblockTransactionsDisabled)
        );
        let request = review_request("nonceKey", serde_json::json!("0x5b"));
        let tx = create_tx(&api, &block, request, db.clone()).unwrap();
        assert!(transact_at(&api, &block, db, tx).unwrap().is_success());
    }

    /// Requests shaped like a system transaction (from 0x0, gas 0) are validated.
    #[test]
    fn system_shaped_requests_are_validated() {
        use alloy::primitives::{bytes, U256};
        let api = review_api();
        let (block, db) = priced_block(bytes!("00"), U256::ZERO);
        for field in ["value", "nonceKey"] {
            let mut json =
                serde_json::to_value(review_request(field, serde_json::json!("0x0"))).unwrap();
            json["from"] = serde_json::json!(alloy::primitives::Address::ZERO);
            json["gas"] = serde_json::json!("0x0");
            let tx = create_tx(
                &api,
                &block,
                serde_json::from_value(json).unwrap(),
                db.clone(),
            )
            .unwrap();
            let error = transact_at(&api, &block, db.clone(), tx).unwrap_err();
            assert!(
                matches!(
                    error,
                    evm2::registry::HandlerError::IntrinsicGasTooLow { .. }
                ),
                "{field}: {error:?}"
            );
        }
    }

    /// A transaction check without a dedicated error is a transaction error, so a
    /// multicall reports it for its own call only; the RPC error is unchanged.
    #[test]
    fn rejected_transactions_are_transaction_errors() {
        use alloy::primitives::{bytes, U256};
        let api = review_api();
        let (block, db) = priced_block(bytes!("00"), U256::ZERO);
        let request = review_request(
            "calls",
            serde_json::json!([
                {"to": "0x1111111111111111111111111111111111111112"},
                {"data": "0x00"}
            ]),
        );
        let tx = create_tx(&api, &block, request, db.clone()).unwrap();
        let error = transact_at(&api, &block, db, tx).unwrap_err();
        assert!(matches!(
            error.external_ref::<TempoInvalidTransaction>(),
            Some(TempoInvalidTransaction::Rejected(_))
        ));
        let error = api.rpc_error(&error);
        assert_eq!(error.code(), DebankErrorCode::EvmFailed as i32);
        assert_eq!(
            error.message(),
            "only the first call in a batch can be CREATE"
        );
    }

    #[test]
    fn zero_gas_price_call_sees_zero_basefee() {
        use alloy::primitives::{address, bytes, U256};
        use evm2::{bytecode::Bytecode, evm::InMemoryDB, AccountInfo};
        let api = review_api();
        let block = BlockEnvExt {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: alloy::primitives::U256::from(100_000_000u64),
            basefee: alloy::primitives::U256::from(1_000u64),
            ..Default::default()
        };
        let target = address!("1111111111111111111111111111111111111112");
        let mut db = InMemoryDB::default();
        // BASEFEE PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN
        let code = Bytecode::new_legacy(bytes!("4860005260206000f3"));
        db.insert_account_info(
            &target,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code)),
        );
        // A priced call needs a USD fee token (default pathUSD) with a caller balance.
        {
            use leafage_evm_chains::tempo::precompile::storage_types::StorageKey;
            let token = address!("20c0000000000000000000000000000000000000");
            let marker = Bytecode::new_legacy(bytes!("ef"));
            db.insert_account_info(
                &token,
                AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), Some(marker)),
            );
            let mut currency = [0u8; 32];
            currency[..3].copy_from_slice(b"USD");
            currency[31] = 6;
            db.insert_account_storage(&token, &U256::from(4), &U256::from_be_bytes(currency));
            let caller = address!("1111111111111111111111111111111111111111");
            db.insert_account_storage(
                &token,
                &caller.mapping_slot(U256::from(9)),
                &(U256::MAX >> 1),
            );
        }
        for (field, value, expected) in [
            ("value", serde_json::json!("0x0"), 0u64),
            ("gasPrice", serde_json::json!("0x0"), 0),
            ("maxFeePerGas", serde_json::json!("0x0"), 0),
            ("keyType", serde_json::json!("p256"), 0),
            ("maxPriorityFeePerGas", serde_json::json!("0x0"), 1_000),
        ] {
            let request = review_request(field, value);
            let tx = create_tx(&api, &block, request.clone(), db.clone()).unwrap();
            let result = transact_at(&api, &block, db.clone(), tx).unwrap();
            assert_eq!(
                result.output.as_ref(),
                U256::from(expected).to_be_bytes::<32>(),
                "transact {field}"
            );
            let tx = create_tx(&api, &block, request, db.clone()).unwrap();
            let (result, _) = inspect_at(
                &api,
                &block,
                db.clone(),
                TracingInspectorConfig::default_parity(),
                |_| (),
                tx,
            )
            .unwrap();
            assert_eq!(
                result.output.as_ref(),
                U256::from(expected).to_be_bytes::<32>(),
                "inspect_tx_commit {field}"
            );
        }

        // Only a blob fee was supplied. The writer fills the execution cap
        // from the block, but uses the original request to price the call.
        let mut request = review_request("nonceKey", serde_json::json!("0x0"));
        request.inner.blob_versioned_hashes = Some(vec![alloy::primitives::B256::repeat_byte(1)]);
        request.inner.max_fee_per_blob_gas = Some(10);
        let mut tx = create_tx(&api, &block, request.clone(), db.clone()).unwrap();
        assert_eq!(tx.max_fee_per_gas(), 1_000);
        assert_eq!(tx.max_priority_fee_per_gas(), Some(0));
        let call = transact_at(&api, &block, db.clone(), tx.clone()).unwrap();
        assert_eq!(call.output.as_ref(), &[0u8; 32]);
        tx.inner_mut().set_gas_estimation();
        assert_eq!(
            gas_allowance_at(&api, &block, EmptyDB::default(), &request, &tx).unwrap(),
            u64::MAX
        );
        let estimate = transact_at(&api, &block, db.clone(), tx).unwrap();
        assert_eq!(
            estimate.output.as_ref(),
            U256::from(1_000).to_be_bytes::<32>()
        );

        // At zero base fee, a positive cap alone does not price the request.
        let zero_basefee = BlockEnvExt {
            basefee: U256::ZERO,
            ..block
        };
        request.inner.max_fee_per_gas = Some(7);
        for (tip, expected) in [(None, u64::MAX), (Some(1), 0)] {
            request.inner.max_priority_fee_per_gas = tip;
            let tx = create_tx(&api, &zero_basefee, request.clone(), EmptyDB::default()).unwrap();
            assert_eq!(
                gas_allowance_at(&api, &zero_basefee, EmptyDB::default(), &request, &tx).unwrap(),
                expected
            );
        }

        // reth's estimate path keeps the block basefee for zero-priced requests.
        let mut tx = create_tx(
            &api,
            &block,
            review_request("gasPrice", serde_json::json!("0x0")),
            db.clone(),
        )
        .unwrap();
        tx.inner_mut().set_gas_estimation();
        let result = transact_at(&api, &block, db.clone(), tx).unwrap();
        assert_eq!(
            result.output.as_ref(),
            U256::from(1_000u64).to_be_bytes::<32>(),
            "estimation keeps basefee"
        );
    }

    #[test]
    fn fee_token_error_data_uses_checksummed_address() {
        let address = alloy::primitives::address!("abcdefabcdefabcdefabcdefabcdefabcdef0001");
        let token = address.to_checksum(None);
        for (error, expected) in [
            (
                TempoInvalidTransaction::FeeTokenNotTip20 { address },
                serde_json::json!({"name":"FeeTokenNotTip20Error", "token":token}),
            ),
            (
                TempoInvalidTransaction::FeeTokenNotUsdCurrency {
                    address,
                    currency: "EUR".into(),
                },
                serde_json::json!({"name":"FeeTokenNotUsdError", "token":token, "currency":"EUR"}),
            ),
        ] {
            let error = error.to_rpc_error();
            assert_eq!(error.code(), -32003);
            let data: serde_json::Value =
                serde_json::from_str(error.data().unwrap().get()).unwrap();
            assert_eq!(data, expected);
        }
    }

    #[test]
    fn expiring_nonce_transaction_error_maps_to_nonce_rpc_error() {
        let error = TempoInvalidTransaction::NonceManagerError("replay".into()).to_rpc_error();
        assert_eq!(error.code(), DebankErrorCode::NonceError as i32);
        assert_eq!(error.message(), "nonce manager error: replay");
    }

    // -- derive_scope_counts (FU-2) -----------------------------------------

    fn make_scope(
        target: alloy::primitives::Address,
        rules: Vec<(alloy::primitives::FixedBytes<4>, Vec<alloy::primitives::Address>)>,
    ) -> leafage_evm_types::CallScope {
        leafage_evm_types::CallScope {
            target,
            selector_rules: rules
                .into_iter()
                .map(|(selector, recipients)| leafage_evm_types::SelectorRule {
                    selector,
                    recipients,
                })
                .collect(),
        }
    }

    #[test]
    fn derive_scope_counts_none_returns_default() {
        let counts = derive_scope_counts(None);
        assert!(!counts.has_allowed_calls);
        assert_eq!(counts.scopes, 0);
        assert_eq!(counts.selectors, 0);
        assert_eq!(counts.selector_sets, 0);
        assert_eq!(counts.constrained_selectors, 0);
        assert_eq!(counts.recipients, 0);
    }

    #[test]
    fn derive_scope_counts_empty_marks_has_allowed_calls() {
        let counts = derive_scope_counts(Some(&[]));
        assert!(counts.has_allowed_calls);
        assert_eq!(counts.scopes, 0);
        assert_eq!(counts.selectors, 0);
        assert_eq!(counts.selector_sets, 0);
        assert_eq!(counts.constrained_selectors, 0);
        assert_eq!(counts.recipients, 0);
    }

    #[test]
    fn derive_scope_counts_aggregates_across_nested_rules() {
        use alloy::primitives::{address, FixedBytes};

        let scopes = vec![
            make_scope(
                address!("0x20C0000000000000000000000000000000000001"),
                vec![
                    // 1 selector with 2 recipients (constrained)
                    (
                        FixedBytes::from([0xa9, 0x05, 0x9c, 0xbb]),
                        vec![
                            address!("0x1111111111111111111111111111111111111111"),
                            address!("0x2222222222222222222222222222222222222222"),
                        ],
                    ),
                    // 1 selector with 0 recipients (unconstrained)
                    (FixedBytes::from([0x09, 0x5e, 0xa7, 0xb3]), Vec::new()),
                ],
            ),
            make_scope(
                address!("0x20C0000000000000000000000000000000000002"),
                vec![
                    // 1 selector with 1 recipient (constrained)
                    (
                        FixedBytes::from([0xa9, 0x05, 0x9c, 0xbb]),
                        vec![address!("0x3333333333333333333333333333333333333333")],
                    ),
                ],
            ),
            // A target with no selector rules must not create a selector-set row.
            make_scope(
                address!("0x20C0000000000000000000000000000000000003"),
                Vec::new(),
            ),
        ];

        let counts = derive_scope_counts(Some(&scopes));
        assert!(counts.has_allowed_calls);
        assert_eq!(counts.scopes, 3, "3 targets");
        assert_eq!(counts.selectors, 3, "2 + 1 selectors");
        assert_eq!(counts.selector_sets, 2, "only 2 targets have selectors");
        assert_eq!(counts.constrained_selectors, 2, "1 + 1 with non-empty recipients");
        assert_eq!(counts.recipients, 3, "2 + 1 recipients total");
    }

}
