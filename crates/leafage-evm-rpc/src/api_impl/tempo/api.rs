use crate::api_impl::core::{
    ApiCore, EvmExecutor, GasFeeHandler, GetTransactionError, SimulationFormatter, ToJsonRpcError,
    TxSetter,
};
use crate::api_impl::mainnet::evm::create_mainnet_txn_env;
use crate::api_impl::ApiImpl;
use crate::error::{database_rpc_err, invalid_params_rpc_err, rpc_error_with_code};
use alloy::rpc::types::state::StateOverride;
use alloy_evm::EvmEnv;
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::tempo::hardfork::TempoHardfork;
use leafage_evm_chains::tempo::tx::TempoTxEnv;
use leafage_evm_chains::tempo::{TempoEvm, TempoInvalidTransaction};
use leafage_evm_storage::EvmStorageRead;
use leafage_evm_types::{
    BlockEnv, BlockInfo, CallRequest, DebankErrorCode, TempoCallExtension, TempoKeyAuthGasInfo,
    TempoPrimitiveSignatureInfo,
};
use revm::context::result::{EVMError, ExecutionResult, HaltReason, InvalidTransaction};
use revm::context::Transaction as TransactionTrait;
use revm::database::WrapDatabaseRef;
use revm::inspector::NoOpInspector;
use revm::{DatabaseCommit, DatabaseRef, ExecuteEvm, InspectCommitEvm};
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
use std::fmt::Debug;

/// DB wrapper that injects `0xef` bytecode for ValidatorConfigV2 at T2+ blocks.
///
/// Writer injects this code via `apply_pre_execution_changes` at the T2 activation
/// block. Pipeline may not sync this state change. This wrapper transparently makes
/// VCV2 appear to have code, fixing the +2100 cold-access gas diff.
#[derive(Debug)]
struct Vcv2CodeInjector<DB> {
    inner: DB,
    is_t2: bool,
}

impl<DB> Vcv2CodeInjector<DB> {
    fn new(inner: DB, chain_id: u64, block_timestamp: u64) -> Self {
        let is_t2 = leafage_evm_chains::tempo::hardfork::TempoHardfork::for_chain(
            chain_id,
            block_timestamp,
        )
        .is_t2();
        Self { inner, is_t2 }
    }
}

impl<DB: DatabaseCommit> DatabaseCommit for Vcv2CodeInjector<DB> {
    fn commit(&mut self, changes: revm::state::EvmState) {
        self.inner.commit(changes);
    }
}

impl<DB: DatabaseRef> DatabaseRef for Vcv2CodeInjector<DB> {
    type Error = DB::Error;

    fn basic_ref(
        &self,
        address: revm::primitives::Address,
    ) -> Result<Option<revm::state::AccountInfo>, Self::Error> {
        let mut info = self.inner.basic_ref(address)?;
        if self.is_t2
            && address == leafage_evm_chains::tempo::precompile::VALIDATOR_CONFIG_V2_ADDRESS
        {
            let code = revm::bytecode::Bytecode::new_legacy(
                alloy::primitives::Bytes::from_static(&[0xef]),
            );
            let acc = info.get_or_insert_with(Default::default);
            if acc.is_empty_code_hash() {
                acc.code_hash = code.hash_slow();
                acc.code = Some(code);
            }
        }
        Ok(info)
    }

    fn code_by_hash_ref(
        &self,
        code_hash: revm::primitives::B256,
    ) -> Result<revm::bytecode::Bytecode, Self::Error> {
        self.inner.code_by_hash_ref(code_hash)
    }

    fn storage_ref(
        &self,
        address: revm::primitives::Address,
        index: revm::primitives::U256,
    ) -> Result<revm::primitives::U256, Self::Error> {
        self.inner.storage_ref(address, index)
    }

    fn block_hash_ref(&self, number: u64) -> Result<revm::primitives::B256, Self::Error> {
        self.inner.block_hash_ref(number)
    }
}

/// Tempo RPC execution settings and its block-scoped commitment reader.
#[derive(Clone)]
pub struct TempoEvmCustomConfig<S> {
    pub(super) chain_id: u64,
    pub(super) pin: super::Pin<S>,
    pub(super) reader: Option<super::CommitmentReader>,
}

type TempoApiImpl<DB> =
    ApiImpl<DB, TempoHardfork, TempoEvmCustomConfig<<DB as EvmStorageRead>::StateDB>>;

impl<DB: EvmStorageRead> TempoApiImpl<DB> {
    fn is_t14(&self, block: &BlockEnv) -> bool {
        self.evm_cfg.custom_cfg.as_ref().is_some_and(|cfg| {
            TempoHardfork::for_chain(cfg.chain_id, block.timestamp.saturating_to()).is_t14()
        })
    }

    fn cfg_for_call(&self, block_env: &BlockEnv) -> revm::context::CfgEnv<TempoHardfork> {
        let mut cfg = self.evm_cfg.cfg.clone();
        // RPC zero means unlimited, not a literal zero REVM validation cap.
        // With no explicit cap, use Tempo's fork instead of Ethereum Osaka's.
        cfg.tx_gas_limit_cap = Some(match cfg.tx_gas_limit_cap {
            Some(0) => u64::MAX,
            Some(cap) => cap,
            None => TempoHardfork::for_chain(self.evm_cfg.cfg.chain_id, block_env.timestamp.saturating_to())
                .as_official()
                .tx_gas_limit_cap()
                .unwrap_or(u64::MAX),
        });
        cfg
    }

    /// reth `prepare_call_env` lowers the basefee to 0 when the call's gas price is 0.
    /// reth's TxEnv gas price is the effective price (min(maxFee, basefee + tip) for
    /// 1559/AA); Leafage stores maxFee there, so compare the effective price instead.
    /// reth's estimate path does not lower the basefee, so estimation runs keep it.
    fn block_env_for_call(block_env: &BlockEnv, tx: &TempoTxEnv) -> BlockEnv {
        let mut block_env = block_env.clone();
        if !tx.gas_estimation && tx.effective_gas_price(block_env.basefee as u128) == 0 {
            block_env.basefee = 0;
        }
        block_env
    }
}

impl ToJsonRpcError for TempoInvalidTransaction {
    fn to_rpc_error(&self) -> jsonrpsee::types::ErrorObjectOwned {
        match self {
            TempoInvalidTransaction::EthInvalidTransaction(error) => error.to_rpc_error(),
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
            | TempoInvalidTransaction::ExpiringNonceNonceNotZero => rpc_error_with_code(
                DebankErrorCode::NonceError as i32,
                self.to_string(),
            ),
            TempoInvalidTransaction::ConfigurableAccount(_) | TempoInvalidTransaction::KeychainPrecompileError(_) => {
                rpc_error_with_code(-32003, self.to_string())
            }
            // The official node maps these through reth EthApiError::EvmCustom.
            TempoInvalidTransaction::AccessKeyCannotAuthorizeOtherKeys
            | TempoInvalidTransaction::KeyAuthorizationSignatureRecoveryFailed
            | TempoInvalidTransaction::KeyAuthorizationNotSignedByRoot { .. }
            | TempoInvalidTransaction::KeychainValidationFailed { .. }
            | TempoInvalidTransaction::KeyAuthorizationChainIdMismatch { .. }
            | TempoInvalidTransaction::CallsValidation(_) => {
                rpc_error_with_code(-32603, format!("Revm error: {self}"))
            }
        }
    }
}

impl GetTransactionError for TempoInvalidTransaction {
    fn get_transaction_error(&self) -> Option<InvalidTransaction> {
        match self {
            Self::EthInvalidTransaction(error) => Some(error.clone()),
            _ => None,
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
        TempoPrimitiveSignatureInfo::ConfigurableAccount(bytes) =>
            GrantSignature::Configurable(decode_grant_signature(&bytes)?),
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
            }).into()
        }
        TempoPrimitiveSignatureInfo::WebAuthn(signature) => {
            PrimitiveSignature::WebAuthn(WebAuthnSignature {
                r: signature.r,
                s: signature.s,
                pub_key_x: signature.pub_key_x,
                pub_key_y: signature.pub_key_y,
                webauthn_data: signature.webauthn_data,
            }).into()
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
    let max_fee = request.max_fee_per_gas.ok_or_else(invalid_signature)?;
    let priority_fee = request
        .max_priority_fee_per_gas
        .ok_or_else(invalid_signature)?;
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

/// Independent calls discard their temporary changes, including on unwind.
struct CommitmentCheckpoint(usize);

impl Drop for CommitmentCheckpoint {
    fn drop(&mut self) {
        leafage_evm_chains::tempo::commitment::revert(self.0);
    }
}

impl<DB> EvmExecutor for TempoApiImpl<DB>
where
    DB: EvmStorageRead + Sync + Send + 'static,
{
    type Tx = TempoTxEnv;
    type TransactionError = TempoInvalidTransaction;
    type EvmHaltReason = HaltReason;

    fn create_txn_env<StateDB: DatabaseRef>(
        &self,
        _block: &BlockInfo,
        block_env: &BlockEnv,
        mut request: CallRequest,
        db: StateDB,
        chain_id: u64,
    ) -> RpcResult<Self::Tx> {
        use leafage_evm_chains::tempo::tx::{
            TempoCall, TempoKeyAuthGas, TempoSigType, TempoTxFields,
        };
        use revm::primitives::TxKind;

        // Only the selected chain interprets the opaque request extensions.
        let te: TempoCallExtension = request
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
            block_env.timestamp.saturating_to(),
        );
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
                let nonce = if nk == revm::primitives::U256::MAX && hardfork.is_t1() {
                    0u64 // required before T12; unsigned requests keep 0 from T12
                } else {
                    let caller = request.inner.from.unwrap_or_default();
                    let slot = caller.mapping_slot(revm::primitives::U256::ZERO);
                    let slot = nk.mapping_slot(slot);
                    db.storage_ref(NONCE_PRECOMPILE_ADDRESS, slot)
                        .map(|v| v.saturating_to::<u64>())
                        .map_err(|error| database_rpc_err(error.to_string()))?
                };
                request.inner.nonce = Some(nonce);
            }
        } else if te.fee_payer_signature.is_some() && request.inner.nonce.is_none() {
            let nonce = db
                .basic_ref(request.inner.from.unwrap_or_default())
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
        let grant_mock = match (&te.key_authorization_simulation, &te.key_authorization) {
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
        let configurable_signature = match &te.configurable_account_simulation {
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

        // Build standard TxEnv.
        let mut base =
            create_mainnet_txn_env(block_env, self.evm_cfg.cfg.clone(), request, db, chain_id)?;
        if let Some(nonce) = aa_nonce {
            base.nonce = nonce;
        }

        // Match TempoTransactionRequest::has_aa_fields, including fields that
        // can select AA without an explicit calls list or nonce key.
        let has_aa_fields = tempo_calls.as_ref().is_some_and(|c| !c.is_empty())
            || tempo_authorization_list
                .as_ref()
                .is_some_and(|l| !l.is_empty())
            || nonce_key.is_some()
            || key_authorization.is_some()
            || te.key_authorization_simulation.is_some()
            || configurable_signature.is_some()
            || key_id.is_some()
            || key_type.is_some()
            || key_data.is_some()
            || fee_token.is_some()
            || fee_payer.is_some()
            || te.fee_payer_signature.is_some()
            || valid_after.is_some()
            || valid_before.is_some();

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
            if let Some(to) = base.kind.to() {
                aa_calls.push(TempoCall {
                    to: TxKind::Call(*to),
                    value: base.value,
                    input: base.data.clone(),
                });
            }

            Some(TempoTxFields {
                aa_calls,
                nonce_key: nonce_key.unwrap_or_default(),
                sig_type: if configurable_signature.is_some() { TempoSigType::ConfigurableAccount } else { sig_type },
                configurable_signature,
                has_fee_payer_signature: te.fee_payer_signature.is_some(),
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

        Ok(TempoTxEnv {
            base,
            tempo_fields,
            resolved_fee_token: None,
            tx_hash: revm::primitives::B256::ZERO,
            stateful_simulation_replay_id: None,
            unique_tx_identifier: Some(
                leafage_evm_chains::tempo::tx::RPC_SIMULATION_UNIQUE_TX_IDENTIFIER,
            ),
            gas_estimation: false,
        })
    }

    fn apply_pre_execution_changes<StateDB>(
        &self,
        _header: impl alloy::consensus::BlockHeader,
        block_env: &BlockEnv,
        state: &mut StateDB,
    ) -> RpcResult<()>
    where
        StateDB: revm::DatabaseCommit + revm::DatabaseRef + core::fmt::Debug,
        StateDB::Error: Sync + Send + 'static,
    {
        use leafage_evm_chains::tempo::hardfork::TempoHardfork;
        use leafage_evm_chains::tempo::precompile::VALIDATOR_CONFIG_V2_ADDRESS;

        // T2: inject 0xef bytecode into ValidatorConfigV2 if not already present.
        // Writer does this in apply_pre_execution_changes at T2 activation.
        // Pipeline may not sync this code change, so we inject it on every T2+ call.
        let ts: u64 = block_env.timestamp.saturating_to();
        if TempoHardfork::for_chain(self.evm_cfg.cfg.chain_id, ts).is_t2() {
            let info = state
                .basic_ref(VALIDATOR_CONFIG_V2_ADDRESS)
                .map_err(|error| database_rpc_err(error.to_string()))?
                .unwrap_or_default();
            if info.is_empty_code_hash() {
                use revm::bytecode::Bytecode;
                use revm::state::Account;
                // Like writer's deploy_precompile_at_boundary: keep the account info
                // and storage, install the marker and only touch the account.
                let code = Bytecode::new_legacy(alloy::primitives::Bytes::from_static(&[0xef]));
                let mut acc = Account::from(info);
                acc.info.code_hash = code.hash_slow();
                acc.info.code = Some(code);
                acc.mark_touch();
                let mut changes = revm::state::EvmState::default();
                changes.insert(VALIDATOR_CONFIG_V2_ADDRESS, acc);
                state.commit(changes);
            }
        }
        Ok(())
    }

    fn transact<StateDB: DatabaseRef + Debug>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        tx: Self::Tx,
    ) -> Result<
        ExecutionResult<Self::EvmHaltReason>,
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB::Error: Sync + Send + 'static,
    {
        let evm_env = EvmEnv::new(
            self.cfg_for_call(block_env),
            Self::block_env_for_call(block_env, &tx),
        );
        let ts: u64 = block_env.timestamp.saturating_to();
        let db = Vcv2CodeInjector::new(state, self.evm_cfg.cfg.chain_id, ts);
        let wrap_database_ref = WrapDatabaseRef(db);
        let mut evm = TempoEvm::new(evm_env, wrap_database_ref, NoOpInspector {}, false);
        let _restore = CommitmentCheckpoint(leafage_evm_chains::tempo::commitment::checkpoint());
        evm.transact(tx).map(|res| res.result.into())
    }

    fn with_call_executor<StateDB, R>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        f: impl FnOnce(&mut crate::api_impl::core::CallExecutor<'_, Self, StateDB>) -> R,
    ) -> R
    where
        StateDB: DatabaseRef + Debug + Clone,
        StateDB::Error: Sync + Send + 'static,
    {
        let _guard = self.evm_cfg.custom_cfg.as_ref()
            .and_then(|cfg| cfg.reader.as_ref())
            .map(super::CommitmentReader::scope);
        f(&mut |tx| self.transact(block_env, state.clone(), tx))
    }

    fn simulation_formatter(&self, block: &BlockEnv) -> Option<SimulationFormatter<HaltReason>> {
        self.is_t14(block)
            .then_some(super::events::simulation_result)
    }

    fn inspect_tx_commit<StateDB, R, F>(
        &self,
        block_env: &BlockEnv,
        state: StateDB,
        inspector_cfg: TracingInspectorConfig,
        inspector_collect: F,
        tx: Self::Tx,
    ) -> Result<
        (ExecutionResult<Self::EvmHaltReason>, R),
        EVMError<StateDB::Error, Self::TransactionError>,
    >
    where
        StateDB: DatabaseCommit + DatabaseRef + Debug,
        StateDB::Error: Sync + Send + 'static,
        F: FnOnce(TracingInspector) -> R,
    {
        let evm_env = EvmEnv::new(
            self.cfg_for_call(block_env),
            Self::block_env_for_call(block_env, &tx),
        );
        let ts: u64 = block_env.timestamp.saturating_to();
        let db = Vcv2CodeInjector::new(state, self.evm_cfg.cfg.chain_id, ts);
        let wrap_database_ref = WrapDatabaseRef(db);
        let mut inspector = TracingInspector::new(inspector_cfg);
        let is_aa = tx.tempo_fields.is_some();
        let caller = tx.base.caller;
        let res = {
            let mut evm = TempoEvm::new(evm_env, wrap_database_ref, &mut inspector, true);
            let checkpoint = leafage_evm_chains::tempo::commitment::checkpoint();
            evm.inspect_tx_commit(tx)
                .inspect_err(|_| leafage_evm_chains::tempo::commitment::revert(checkpoint))?
        };
        if is_aa {
            // AA subcalls start below the batch checkpoint, leaving a synthetic
            // inspector root whose caller is not initialized by a call hook.
            inspector.set_transaction_caller(caller);
        }
        Ok((res.into(), inspector_collect(inspector)))
    }
}

impl<DB> GasFeeHandler for TempoApiImpl<DB>
where
    DB: EvmStorageRead + Sync + Send + 'static,
{
    type Tx = TempoTxEnv;

    fn consensus_tx_gas_limit_cap(
        &self,
        _spec: revm::primitives::hardfork::SpecId,
        block_env: &BlockEnv,
    ) -> u64 {
        TempoHardfork::for_chain(self.evm_cfg.cfg.chain_id, block_env.timestamp.saturating_to())
            .as_official()
            .tx_gas_limit_cap()
            .unwrap_or(u64::MAX)
    }

    fn virtual_balance(&self) -> Option<alloy::primitives::U256> {
        Some(leafage_evm_chains::tempo::VIRTUAL_BALANCE)
    }

    fn prepare_estimate_request(&self, block: &BlockEnv, request: &mut CallRequest) -> u64 {
        use alloy::primitives::{Signature, U256};

        if !self.is_t14(block) {
            return 0;
        }
        let marker = Signature::new(U256::ZERO, U256::ZERO, false);
        if request
            .other
            .get_deserialized::<Signature>("feePayerSignature")
            .and_then(Result::ok)
            != Some(marker)
        {
            return 0;
        }
        // With an unspecified sponsor the writer reserves a cold account access
        // and estimates the remaining gas as a transaction with no payer.
        const COLD_ACCOUNT_ACCESS: u64 = 2_600;
        request.other.remove("feePayerSignature");
        request.gas = request
            .gas
            .map(|gas| gas.saturating_sub(COLD_ACCOUNT_ACCESS));
        COLD_ACCOUNT_ACCESS
    }

    fn gas_allowance<StateDB: DatabaseRef>(
        &self,
        _request: &CallRequest,
        tx: &Self::Tx,
        db: &StateDB,
        block_env: &BlockEnv,
    ) -> RpcResult<u64> {
        let payer = tx
            .tempo_fields
            .as_ref()
            .and_then(|fields| fields.fee_payer)
            .unwrap_or(tx.caller());
        Ok(
            leafage_evm_chains::tempo::precompile::tempo_caller_gas_allowance(
                db,
                tx,
                payer,
                tx.gas_price(),
                block_env.timestamp.saturating_to::<u64>(),
                self.evm_cfg.cfg.chain_id,
            )
            .unwrap_or(u64::MAX),
        )
    }
}

impl TxSetter for TempoTxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.base.gas_limit = gas_limit;
    }

    fn set_gas_estimation(&mut self) {
        self.gas_estimation = true;
    }

    fn set_stateful_simulation_context(
        &mut self,
        block_hash: leafage_evm_types::H256,
        index: u64,
    ) {
        TempoTxEnv::set_stateful_simulation_context(self, block_hash, index);
    }
}

impl<DB> ApiCore for TempoApiImpl<DB>
where
    DB: EvmStorageRead + Clone + Sync + Send + 'static,
{
    fn check_public_addresses(
        &self,
        addresses: impl IntoIterator<Item = alloy::primitives::Address>,
    ) -> RpcResult<()> {
        if let Some(config) = &self.evm_cfg.custom_cfg {
            config.check_addresses(addresses)?;
        }
        Ok(())
    }

    fn enter_block(
        &self,
        state: &DB::StateDB,
        block: &std::sync::Arc<BlockInfo>,
    ) -> impl Sized + 'static {
        self.evm_cfg
            .custom_cfg
            .as_ref()
            .map(|cfg| cfg.pin(state, block).scope())
    }

    fn for_multicall(
        self: &std::sync::Arc<Self>,
        state: &DB::StateDB,
        block: &std::sync::Arc<BlockInfo>,
    ) -> std::sync::Arc<Self> {
        let mut api = self.as_ref().clone();
        if let Some(cfg) = &mut api.evm_cfg.custom_cfg {
            cfg.reader = Some(cfg.pin(state, block));
        }
        std::sync::Arc::new(api)
    }

    fn check_call_addresses(
        &self,
        requests: &[CallRequest],
        is_multicall: bool,
        overrides: Option<&StateOverride>,
    ) -> RpcResult<()> {
        let Some(config) = &self.evm_cfg.custom_cfg else {
            return Ok(());
        };
        if is_multicall {
            config.check_multicall_requests(requests)?;
        } else {
            config.check_addresses(requests.iter().flat_map(super::request_addresses))?;
        }
        if let Some(overrides) = overrides {
            config.check_addresses(overrides.keys().copied())?;
        }
        Ok(())
    }
}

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
    use leafage_evm_chains::tempo::precompile::VALIDATOR_CONFIG_V2_ADDRESS;
    use revm::database::EmptyDB;

    pub(super) fn review_api() -> TempoApiImpl<estimate_request_tests::EstimateState> {
        let mut cfg = revm::context::CfgEnv::new_with_spec(TempoHardfork::T10);
        cfg.chain_id = 4217;
        cfg.disable_balance_check = true;
        cfg.disable_base_fee = true;
        ApiImpl::new(
            estimate_request_tests::EstimateState::default(),
            cfg,
            TempoEvmCustomConfig::new(4217, estimate_request_tests::EstimateState::default(), None),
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
        use revm::{bytecode::Bytecode, database::InMemoryDB, state::AccountInfo};
        let api = review_api();
        let block = BlockEnv {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: 100_000_000,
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
                delegate,
                AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
            );
            let tx = api
                .create_txn_env(&Default::default(), &block, request, &db, 4217)
                .unwrap();
            let result = api.transact(&block, &db, tx).unwrap();
            assert!(result.is_success());
            assert_eq!(
                result.output().unwrap().as_ref(),
                U256::from(42).to_be_bytes::<32>()
            );
        }
    }

    /// L-6: writer rejects a T3+ access-key call whose first call is CREATE with
    /// -32603 "Revm error: access-key transactions cannot use CREATE as the first call".
    #[test]
    fn review_access_key_create_first_call_returns_official_error() {
        let api = review_api();
        let block = BlockEnv {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: 100_000_000,
            ..Default::default()
        };
        let request: CallRequest = serde_json::from_value(serde_json::json!({
            "from":"0x1111111111111111111111111111111111111111","gas":"0xf4240",
            "keyId":"0x1111111111111111111111111111111111111112",
            "calls":[{"data":"0x00"}]
        }))
        .unwrap();
        let db = EmptyDB::default();
        let tx = api
            .create_txn_env(&Default::default(), &block, request, db, 4217)
            .unwrap();
        let error = api.transact(&block, db, tx).unwrap_err().to_rpc_error();
        assert_eq!(error.code(), -32603, "{error:?}");
        assert_eq!(
            error.message(),
            "Revm error: access-key transactions cannot use CREATE as the first call"
        );
    }

    #[test]
    fn review_invalid_fee_payer_signature_is_rejected() {
        let api = review_api();
        let block = BlockEnv {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: 100_000_000,
            ..Default::default()
        };
        let request = review_request(
            "feePayerSignature",
            serde_json::json!({
                "r":"0x0","s":"0x0","yParity":"0x0"
            }),
        );
        assert!(api
            .create_txn_env(
                &Default::default(),
                &block,
                request,
                EmptyDB::default(),
                4217
            )
            .is_err());
    }

    #[test]
    fn review_single_field_requests_preserve_aa_semantics() {
        let api = review_api();
        let block = BlockEnv {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: 100_000_000,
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
            let tx = api
                .create_txn_env(
                    &Default::default(),
                    &block,
                    review_request(field, value),
                    EmptyDB::default(),
                    4217,
                )
                .unwrap();
            assert!(tx.tempo_fields.is_some(), "{field} must select AA");
            assert_eq!(tx.tempo_fields.as_ref().unwrap().aa_calls.len(), 1);
            if field == "keyType" {
                let result = api.transact(&block, EmptyDB::default(), tx).unwrap();
                assert!(result.is_success());
                assert_eq!(result.gas().tx_gas_used(), 276_000);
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
            let tx = api
                .create_txn_env(
                    &Default::default(),
                    &block,
                    review_request(field, value),
                    EmptyDB::default(),
                    4217,
                )
                .unwrap();
            let error = api.transact(&block, EmptyDB::default(), tx).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        let token = "0x1111111111111111111111111111111111111112";
        let tx = api
            .create_txn_env(
                &Default::default(),
                &block,
                review_request("feeToken", serde_json::json!(token)),
                EmptyDB::default(),
                4217,
            )
            .unwrap();
        let error = api
            .transact(&block, EmptyDB::default(), tx)
            .unwrap_err()
            .to_rpc_error();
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
        let block = BlockEnv {
            timestamp: alloy::primitives::U256::from(1_788_743_086u64),
            gas_limit: 100_000_000,
            ..Default::default()
        };
        let call = serde_json::json!([{
            "to":"0x1111111111111111111111111111111111111113","data":"0xaaaa","input":"0xbbbb"
        }]);
        let tx = api
            .create_txn_env(
                &Default::default(),
                &block,
                review_request("calls", call),
                EmptyDB::default(),
                4217,
            )
            .unwrap();
        let aa_calls = &tx.tempo_fields.as_ref().unwrap().aa_calls;
        assert_eq!(aa_calls[0].input.as_ref(), [0xbb, 0xbb]);

        // Only the outer request rejects conflicting input and data.
        let mut outer = review_request("data", serde_json::json!("0xaaaa"));
        outer.input.input = Some(alloy::primitives::bytes!("bbbb"));
        let error = api
            .create_txn_env(&Default::default(), &block, outer, EmptyDB::default(), 4217)
            .unwrap_err();
        assert_eq!(error.code(), -32602);
    }

    #[test]
    fn zero_gas_price_call_sees_zero_basefee() {
        use alloy::primitives::{address, bytes, U256};
        use revm::{bytecode::Bytecode, database::InMemoryDB, state::AccountInfo};
        let api = review_api();
        let block = BlockEnv {
            timestamp: U256::from(1_788_743_086u64),
            gas_limit: 100_000_000,
            basefee: 1_000,
            ..Default::default()
        };
        let target = address!("1111111111111111111111111111111111111112");
        let mut db = InMemoryDB::default();
        // BASEFEE PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN
        let code = Bytecode::new_legacy(bytes!("4860005260206000f3"));
        db.insert_account_info(
            target,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
        );
        // A priced call needs a USD fee token (default pathUSD) with a caller balance.
        {
            use leafage_evm_chains::tempo::precompile::storage_types::StorageKey;
            let token = address!("20c0000000000000000000000000000000000000");
            let marker = Bytecode::new_legacy(bytes!("ef"));
            db.insert_account_info(
                token,
                AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), marker),
            );
            let mut currency = [0u8; 32];
            currency[..3].copy_from_slice(b"USD");
            currency[31] = 6;
            db.insert_account_storage(token, U256::from(4), U256::from_be_bytes(currency))
                .unwrap();
            let caller = address!("1111111111111111111111111111111111111111");
            db.insert_account_storage(token, caller.mapping_slot(U256::from(9)), U256::MAX >> 1)
                .unwrap();
        }
        for (field, value, expected) in [
            ("value", serde_json::json!("0x0"), 0u64),
            ("gasPrice", serde_json::json!("0x0"), 0),
            ("maxFeePerGas", serde_json::json!("0x0"), 0),
            ("keyType", serde_json::json!("p256"), 0),
            ("maxPriorityFeePerGas", serde_json::json!("0x0"), 1_000),
        ] {
            let request = review_request(field, value);
            let tx = api
                .create_txn_env(&Default::default(), &block, request.clone(), &db, 4217)
                .unwrap();
            let result = api.transact(&block, &db, tx).unwrap();
            assert_eq!(
                result.output().unwrap().as_ref(),
                U256::from(expected).to_be_bytes::<32>(),
                "transact {field}"
            );
            let tx = api
                .create_txn_env(&Default::default(), &block, request, &db, 4217)
                .unwrap();
            let (result, _) = api
                .inspect_tx_commit(
                    &block,
                    db.clone(),
                    TracingInspectorConfig::default_parity(),
                    |_| (),
                    tx,
                )
                .unwrap();
            assert_eq!(
                result.output().unwrap().as_ref(),
                U256::from(expected).to_be_bytes::<32>(),
                "inspect_tx_commit {field}"
            );
        }

        // reth's estimate path keeps the block basefee for zero-priced requests.
        let mut tx = api
            .create_txn_env(
                &Default::default(),
                &block,
                review_request("gasPrice", serde_json::json!("0x0")),
                &db,
                4217,
            )
            .unwrap();
        tx.set_gas_estimation();
        let result = api.transact(&block, &db, tx).unwrap();
        assert_eq!(
            result.output().unwrap().as_ref(),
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

    #[test]
    fn test_vcv2_injector_t2_injects_code_for_missing_account() {
        // EmptyDB returns None for all accounts
        let db = EmptyDB::default();
        let injector = Vcv2CodeInjector::new(db, 4217, 1_774_965_700); // T2+

        let info = injector.basic_ref(VALIDATOR_CONFIG_V2_ADDRESS).unwrap();
        assert!(info.is_some(), "VCV2 should have info at T2");
        let acc = info.unwrap();
        assert!(!acc.is_empty_code_hash(), "VCV2 should have code at T2");
        assert_eq!(
            acc.code.as_ref().map(|c| c.original_byte_slice()),
            Some(&[0xef][..]),
            "VCV2 code should be 0xef"
        );
    }

    #[test]
    fn vcv2_marker_injection_keeps_existing_account_and_storage() {
        use revm::database::{in_memory_db::CacheDB, InMemoryDB};
        use revm::primitives::U256;
        use revm::state::AccountInfo;

        let slot = U256::from(1);
        let mut inner = InMemoryDB::default();
        inner.insert_account_info(
            VALIDATOR_CONFIG_V2_ADDRESS,
            AccountInfo {
                nonce: 3,
                ..Default::default()
            },
        );
        inner
            .insert_account_storage(VALIDATOR_CONFIG_V2_ADDRESS, slot, U256::from(42))
            .unwrap();
        let mut db = CacheDB::new(inner);
        let block = BlockEnv {
            timestamp: U256::from(1_774_965_700u64), // T2+
            ..Default::default()
        };
        review_api()
            .apply_pre_execution_changes(alloy::consensus::Header::default(), &block, &mut db)
            .unwrap();

        let info = db.basic_ref(VALIDATOR_CONFIG_V2_ADDRESS).unwrap().unwrap();
        assert_eq!(
            info.code.as_ref().map(|c| c.original_byte_slice()),
            Some(&[0xef][..])
        );
        assert_eq!(info.nonce, 3, "nonce should be preserved");
        assert_eq!(
            db.storage_ref(VALIDATOR_CONFIG_V2_ADDRESS, slot).unwrap(),
            U256::from(42),
            "storage should survive the marker injection"
        );
    }

    #[test]
    fn test_vcv2_injector_pre_t2_no_injection() {
        let db = EmptyDB::default();
        let injector = Vcv2CodeInjector::new(db, 4217, 1_774_965_599); // pre-T2

        let info = injector.basic_ref(VALIDATOR_CONFIG_V2_ADDRESS).unwrap();
        assert!(info.is_none(), "VCV2 should be None pre-T2 on EmptyDB");
    }

    #[test]
    fn test_vcv2_injector_other_address_passthrough() {
        let db = EmptyDB::default();
        let injector = Vcv2CodeInjector::new(db, 4217, 1_774_965_700); // T2+
        let other = revm::primitives::Address::with_last_byte(0x42);

        let info = injector.basic_ref(other).unwrap();
        assert!(info.is_none(), "other address should still be None");
    }

    #[test]
    fn test_vcv2_injector_existing_account_with_code_untouched() {
        use revm::database::in_memory_db::CacheDB;
        use revm::state::AccountInfo;
        use revm::bytecode::Bytecode;

        let mut db = CacheDB::new(EmptyDB::default());
        // Pre-populate VCV2 with existing code
        let existing_code = Bytecode::new_legacy(alloy::primitives::Bytes::from_static(&[0xfe]));
        db.insert_account_info(
            VALIDATOR_CONFIG_V2_ADDRESS,
            AccountInfo {
                code_hash: existing_code.hash_slow(),
                code: Some(existing_code.clone()),
                nonce: 5,
                ..Default::default()
            },
        );

        let injector = Vcv2CodeInjector::new(&db, 4217, 1_774_965_700); // T2+
        let info = injector.basic_ref(VALIDATOR_CONFIG_V2_ADDRESS).unwrap();
        let acc = info.unwrap();
        assert_eq!(acc.nonce, 5, "nonce should be preserved");
        assert_eq!(
            acc.code.as_ref().map(|c| c.original_byte_slice()),
            Some(&[0xfe][..]),
            "existing code should NOT be overwritten"
        );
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

    #[test]
    fn test_vcv2_injector_existing_empty_account_gets_code() {
        use revm::database::in_memory_db::CacheDB;
        use revm::state::AccountInfo;

        let mut db = CacheDB::new(EmptyDB::default());
        // VCV2 exists in DB but without code (pipeline state)
        db.insert_account_info(
            VALIDATOR_CONFIG_V2_ADDRESS,
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        );

        let injector = Vcv2CodeInjector::new(&db, 4217, 1_774_965_700); // T2+
        let info = injector.basic_ref(VALIDATOR_CONFIG_V2_ADDRESS).unwrap();
        let acc = info.unwrap();
        assert_eq!(acc.nonce, 1, "nonce should be preserved");
        assert_eq!(
            acc.code.as_ref().map(|c| c.original_byte_slice()),
            Some(&[0xef][..]),
            "empty-code account should get 0xef injected"
        );
    }
}
