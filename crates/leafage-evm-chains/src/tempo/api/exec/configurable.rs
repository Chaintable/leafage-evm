//! T14 intrinsic validation runs before protocol nonce writes. Registration is
//! committed after grants are applied, outside the batch of user calls.
use super::*;
use crate::tempo::{
    commitment,
    precompile::{
        configurable_account::{
            valid_account, valid_account_code, ConfigurableAccount, UpgradeEligibility,
        },
        LeafageStorageProvider, PrecompileStorageProvider, StorageCtx,
    },
    tx::QuorumSignature,
};
use evm2::precompile::PrecompileProvider;
use std::collections::HashSet;
use tempo_primitives::transaction::ConfigurableAccountStateError;

pub(super) fn commitment(
    evm: &mut TempoEvm<'_>,
    account: Address,
) -> HandlerResult<alloy::primitives::B256> {
    commitment::read(evm, account).map_err(|error| custom(error.to_string()))
}

pub(super) fn invalid(reason: impl Into<String>) -> HandlerError {
    TempoInvalidTransaction::ConfigurableAccount(reason.into()).into()
}

/// Loads and warms `address`, returning its info.
fn load_account(evm: &mut TempoEvm<'_>, address: Address) -> HandlerResult<evm2::AccountInfo> {
    let mut account = evm.state_mut().account(&address)?;
    account.warm();
    Ok(account.get().cloned().unwrap_or_default())
}

fn signing_roles(fields: &TempoTxFields) -> [Option<&QuorumSignature>; 2] {
    [
        fields.configurable_signature.as_ref(),
        fields
            .key_auth
            .as_ref()
            .and_then(|k| k.signed_authorization.as_ref())
            .and_then(|s| s.signature.configurable()),
    ]
}

pub(super) fn role_and_target_gas(evm: &mut TempoEvm<'_>, tx: &TempoTxEnv) -> HandlerResult<u64> {
    let fields = tx.tempo_fields.as_ref().expect("AA validation");
    let roles = signing_roles(fields);
    let spec = evm.config_spec_id();
    if !spec.is_t14() {
        return if roles.iter().all(Option::is_none) {
            Ok(0)
        } else {
            Err(invalid(
                "configurable account is unavailable in this execution context",
            ))
        };
    }
    let caller = tx.caller;
    let parent_is_delegating = fields.is_keychain;
    let first_create = fields.aa_calls.first().is_some_and(|c| c.to.is_create());
    let pays_protocol_nonce = fields.nonce_key.is_zero() && tx.nonce() == 0;
    let pays_create = !fields.nonce_key.is_zero() && first_create;
    let grant = fields
        .key_auth
        .as_ref()
        .and_then(|ka| ka.signed_authorization.as_ref());
    let grant_key = grant.map(|s| s.authorization.key_id);
    let grant_root = grant
        .filter(|s| s.signature.configurable().is_none())
        .map(|s| s.recover_signer())
        .transpose()
        .map_err(|_| TempoInvalidTransaction::KeyAuthorizationSignatureRecoveryFailed)?;
    let payer = fields
        .has_fee_payer_signature
        .then_some(fields.fee_payer)
        .flatten();
    let delegate = fields
        .key_id
        .filter(|_| fields.configurable_signature.is_none());
    if let Some(signature) = roles[0].filter(|sig| !parent_is_delegating && sig.account() != caller)
    {
        return Err(invalid(format!(
            "configurable account signer mismatch: expected {caller}, actual {}",
            signature.account()
        )));
    }
    let roles = roles.map(|r| r.cloned());
    let targets: Vec<_> = fields
        .aa_calls
        .iter()
        .skip(1)
        .filter_map(|c| c.to.to().copied())
        .collect();
    let initial = fields.aa_calls.first().and_then(|c| c.to.to().copied());
    let mut warm: HashSet<Address> =
        PrecompileProvider::<TempoEvmTypes>::addresses(&crate::tempo::api::TempoPrecompiles::new(spec))
            .into_iter()
            .collect();
    warm.insert(caller);
    warm.extend(initial);
    warm.extend(tx.access_list_or_empty().iter().map(|item| item.address));
    let mut charged = HashSet::new();
    let mut gas = 0;
    let cost = evm.version().gas_params.get(GasId::NewAccountCost);
    if parent_is_delegating {
        let commitment = commitment(evm, caller)?;
        let code = load_account(evm, caller)?.code_hash;
        if !commitment.is_zero() && !valid_account_code(code, commitment) {
            return Err(invalid(format!("invalid configurable account {caller}")));
        }
    }
    for signature in roles.iter().flatten() {
        let address = signature.account();
        if !valid_account(address, spec) {
            return Err(invalid(format!("invalid configurable account {address}")));
        }
        let stored = commitment(evm, address)?;
        let acc = &load_account(evm, address)?;
        if !valid_account_code(acc.code_hash, stored) {
            return Err(invalid(format!("invalid configurable account {address}")));
        }
        let first = charged.insert(address);
        let cold = warm.insert(address);
        if first && address != caller {
            gas += if cold { 2600 } else { 100 };
        }
        signature.validate_account_commitment(stored).map_err(|e| match e {
            ConfigurableAccountStateError::CommitmentMismatch { expected, actual } =>
                invalid(format!("account configuration commitment mismatch: expected {expected}, actual {actual}")),
            _ => invalid(format!("invalid configurable account {address}")),
        })?;
        if stored.is_zero() {
            gas += signature
                .config()
                .derivation_gas()
                .expect("bounded owner count");
            if first {
                gas += cost + 2405 + 512 * signature.config().owners.len() as u64;
                if acc.is_empty()
                    && !(address == caller
                        && (pays_protocol_nonce || (pays_create && acc.nonce == 0)))
                {
                    gas += cost;
                }
            }
        }
    }
    // RPC supplies an unsigned sender. The remaining primitive roles still
    // check retirement in the writer's order, even when addresses coincide.
    for (address, role) in [
        (grant_root, "a key authorization signer"),
        (payer, "the fee payer"),
        (delegate, "an access key"),
    ] {
        if let Some(address) = address {
            let stored = commitment(evm, address)?;
            load_account(evm, address)?;
            let cold = warm.insert(address);
            if charged.insert(address) && address != caller {
                gas += if cold { 2600 } else { 100 };
            }
            if !stored.is_zero() {
                return Err(invalid(format!(
                    "root key of {address} is retired and cannot act as {role}"
                )));
            }
        }
    }
    if let Some(address) = grant_key.filter(|a| *a != caller && !charged.contains(a)) {
        load_account(evm, address)?;
        gas += if warm.insert(address) { 2600 } else { 100 };
    }
    // The first call is part of the base stipend. A first CREATE has no
    // target; every subsequent CALL still needs to be priced.
    for target in targets {
        gas += if warm.insert(target) { 2600 } else { 100 };
    }
    Ok(gas)
}

pub(super) fn register_and_seed_authority(
    evm: &mut TempoEvm<'_>,
    tx: &TempoTxEnv,
) -> HandlerResult<()> {
    let caller = tx.caller;
    let registered_caller = !commitment(evm, caller)?.is_zero();
    let fields = tx.tempo_fields.as_ref();
    let keychain = fields.is_some_and(|f| f.is_keychain);
    let outer = fields.and_then(|f| f.configurable_signature.as_ref());
    let direct = if !keychain && (outer.is_some() || registered_caller) {
        caller
    } else {
        Address::ZERO
    };
    let eligibility = if !tx.authorizations().is_empty()
        || fields.is_some_and(|f| !f.auth_list.is_empty())
    {
        UpgradeEligibility::HasAuthorizationList
    } else if keychain || outer.is_some() {
        UpgradeEligibility::NotPrimitiveRoot
    } else {
        UpgradeEligibility::PrimitiveRoot
    };
    let roles = fields
        .map(signing_roles)
        .unwrap_or([None, None])
        .map(|s| s.cloned());
    let spec = evm.config_spec_id();
    let mut provider = LeafageStorageProvider::new_max_gas(evm, spec);
    provider.set_tip1060_storage_credits(false);
    StorageCtx::enter(&mut provider, || {
        let mut contract = ConfigurableAccount::new();
        for sig in roles.iter().flatten() {
            contract.register(sig.account(), sig.config(), sig.config_commitment())?;
        }
        contract.set_authority(caller, direct, eligibility)
    })
    .map_err(|e| custom(e.to_string()))
}
