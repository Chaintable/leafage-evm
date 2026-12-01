//! TIP-1020 signature verifier precompile (T3+).
//!
//! Ported from Tempo writer `crates/precompiles/src/signature_verifier/`.
//!
//! Stateless precompile that exposes `recover(hash, sig)` and
//! `verify(signer, hash, sig)` to contracts. All real parsing and verification
//! work lives in [`PrimitiveSignature::from_bytes`] and
//! [`PrimitiveSignature::recover_signer`] in `tempo::fee_payer`.
//!
//! Gas:
//! - Secp256k1: 3_000
//! - P256:      8_000
//! - WebAuthn:  8_000
//!
//! Activation: T3+. Registration is gated in [`extend_tempo_precompiles`]; this
//! file additionally guards the dispatch entry as defense in depth.

use alloy::primitives::{Address, Bytes, B256};
use alloy::sol_types::{SolCall, SolError, SolInterface};
use revm::precompile::{PrecompileHalt, PrecompileOutput, PrecompileResult};

use super::error::{Result, TempoPrecompileError};
use super::account_keychain::AccountKeychain;
use super::storage::{ContractStorage, StorageCtx};
use super::{dispatch_call, input_cost, unknown_selector, view, Precompile, SIGNATURE_VERIFIER_ADDRESS};
use crate::tempo::fee_payer::{KeychainSignature, PrimitiveSignature, TempoSignature};
use crate::tempo::hardfork::TempoHardfork;
use tempo_primitives::transaction::{
    ConfigurableAccountSignature, TempoSignature as OfficialSignature,
};

// ===========================================================================
// Gas constants
// ===========================================================================

const SECP256K1_VERIFY_GAS: u64 = 3_000;
const P256_VERIFY_GAS: u64 = 8_000;
const WEBAUTHN_VERIFY_GAS: u64 = 8_000;

/// Max WebAuthn signature payload (mirrors `tempo::fee_payer::MAX_WEBAUTHN_SIGNATURE_LENGTH`).
const MAX_WEBAUTHN_SIGNATURE_LENGTH: usize = 2048;

/// Upper bound on calldata size. ABI-encoded `verify(addr,bytes32,bytes)` with a
/// max-size WebAuthn signature is the worst case: selector(4) + 4 args × 32 bytes
/// + dynamic `bytes` field padded to a 32-byte multiple.
const MAX_CALLDATA_LEN: usize =
    4 + 32 * 4 + (MAX_WEBAUTHN_SIGNATURE_LENGTH + 1).next_multiple_of(32);

// ===========================================================================
// Solidity ABI
// ===========================================================================

pub use tempo_contracts::precompiles::ISignatureVerifier;

// ===========================================================================
// SignatureVerifier struct
// ===========================================================================

/// Stateless TIP-1020 signature verifier precompile.
pub struct SignatureVerifier {
    pub address: Address,
    pub storage: StorageCtx,
}

impl SignatureVerifier {
    pub fn new() -> Self {
        Self {
            address: SIGNATURE_VERIFIER_ADDRESS,
            storage: StorageCtx::default(),
        }
    }

    /// Verify the signature and recover the signer address.
    pub fn recover(&mut self, hash: B256, signature: Bytes) -> Result<Address> {
        let sig = PrimitiveSignature::from_bytes(&signature).map_err(|_| {
            TempoPrecompileError::Revert(
                ISignatureVerifier::InvalidFormat {}.abi_encode().into(),
            )
        })?;

        // Charge per-scheme verification gas before doing the work.
        let verify_gas = match sig {
            PrimitiveSignature::Secp256k1(_) => SECP256K1_VERIFY_GAS,
            PrimitiveSignature::P256(_) => P256_VERIFY_GAS,
            PrimitiveSignature::WebAuthn(_) => WEBAUTHN_VERIFY_GAS,
        };
        self.storage
            .deduct_gas(verify_gas)
            .map_err(|_| TempoPrecompileError::OutOfGas)?;

        sig.recover_signer(&hash).map_err(|_| {
            TempoPrecompileError::Revert(
                ISignatureVerifier::InvalidSignature {}.abi_encode().into(),
            )
        })
    }

    /// Returns `true` if `signature` is a valid signature by `signer` over `hash`.
    /// Reverts on signature parse errors (matches `recover`); returns `false` only
    /// when the signature parses and recovers a different signer.
    pub fn verify(&mut self, signer: Address, hash: B256, signature: Bytes) -> Result<bool> {
        let recovered = self.recover(hash, signature)?;
        Ok(recovered == signer)
    }

    pub fn verify_keychain(
        &mut self,
        account: Address,
        hash: B256,
        signature: Bytes,
    ) -> Result<bool> {
        if self.storage.spec().is_t14() {
            let sig = OfficialSignature::from_bytes(&signature).map_err(|_| invalid_format())?;
            if let Some((keychain, delegate)) = sig.as_keychain().and_then(|keychain| {
                keychain
                    .signature
                    .as_configurable_account()
                    .map(|delegate| (keychain, delegate))
            }) {
                if keychain.user_address != account {
                    return Ok(false);
                }
                let digest = KeychainSignature::signing_hash(hash, account);
                let Some(commitment) =
                    self.verify_configurable_signature(delegate.account(), digest, delegate)?
                else {
                    return Ok(false);
                };
                return Ok(self
                    .active_key(account, delegate.account(), None)?
                    .is_some_and(|key| {
                        key.signature_type == 3 || (key.signature_type < 3 && !commitment.is_zero())
                    }));
            }
        }
        let (embedded_account, key_id, kind) = self.recover_keychain_key(hash, signature)?;
        if embedded_account != account || self.storage.is_retired_root(key_id)? {
            return Ok(false);
        }
        Ok(self
            .active_key(
                account,
                key_id,
                self.storage.spec().is_t14().then_some(kind),
            )?
            .is_some())
    }

    pub fn verify_keychain_admin(
        &mut self,
        account: Address,
        hash: B256,
        signature: Bytes,
    ) -> Result<bool> {
        let (embedded_account, key_id, kind) = self.recover_keychain_key(hash, signature)?;
        if embedded_account != account || self.storage.is_retired_root(key_id)? {
            return Ok(false);
        }
        if key_id == account {
            return Ok(true);
        }
        Ok(self
            .active_key(
                account,
                key_id,
                self.storage.spec().is_t14().then_some(kind),
            )?
            .is_some_and(|key| key.is_admin))
    }

    fn active_key(
        &self,
        account: Address,
        key_id: Address,
        expected: Option<u8>,
    ) -> Result<Option<super::account_keychain::AuthorizedKey>> {
        match AccountKeychain::new().validate_keychain_authorization(
            account,
            key_id,
            self.storage.timestamp().saturating_to::<u64>(),
            expected,
        ) {
            Ok(key) => Ok(Some(key)),
            Err(e) if e.is_system_error() => Err(e),
            Err(_) => Ok(None),
        }
    }

    pub(crate) fn verify_configurable_account(
        &mut self,
        account: Address,
        hash: B256,
        bytes: &[u8],
    ) -> Result<bool> {
        let signature = OfficialSignature::from_bytes(bytes).map_err(|_| invalid_format())?;
        let signature = signature
            .as_configurable_account()
            .ok_or_else(invalid_format)?;
        Ok(self
            .verify_configurable_signature(account, hash, signature)?
            .is_some())
    }

    fn verify_configurable_signature(
        &mut self,
        account: Address,
        hash: B256,
        signature: &ConfigurableAccountSignature,
    ) -> Result<Option<B256>> {
        let (commitment, code_hash) = self.storage.with_account_info(account, |info| {
            Ok((
                crate::tempo::commitment::read(account).map_err(TempoPrecompileError::Fatal)?,
                info.code_hash,
            ))
        })?;
        let derivation = if commitment.is_zero() {
            signature
                .config()
                .derivation_gas()
                .ok_or(TempoPrecompileError::OutOfGas)?
        } else {
            0
        };
        self.storage.deduct_gas(
            signature
                .verification_gas()
                .and_then(|v| v.checked_add(derivation))
                .ok_or(TempoPrecompileError::OutOfGas)?,
        )?;
        if signature.account() != account
            || !super::configurable_account::valid_account(account, self.storage.spec())
            || !super::configurable_account::valid_account_code(code_hash, commitment)
            || signature.validate_account_commitment(commitment).is_err()
        {
            return Ok(None);
        }
        signature.verify_approvals(hash).map_err(|_| {
            TempoPrecompileError::Revert(
                ISignatureVerifier::InvalidSignature {}.abi_encode().into(),
            )
        })?;
        Ok(Some(commitment))
    }

    fn recover_keychain_key(
        &mut self,
        hash: B256,
        signature: Bytes,
    ) -> Result<(Address, Address, u8)> {
        let signature = TempoSignature::from_bytes(&signature).map_err(|_| {
            TempoPrecompileError::Revert(ISignatureVerifier::InvalidFormat {}.abi_encode().into())
        })?;
        let keychain = signature.as_keychain().ok_or_else(|| {
            TempoPrecompileError::Revert(
                ISignatureVerifier::InvalidFormat {}.abi_encode().into(),
            )
        })?;
        if keychain.is_legacy() {
            return Err(TempoPrecompileError::Revert(
                ISignatureVerifier::InvalidFormat {}.abi_encode().into(),
            ));
        }

        let signing_hash = KeychainSignature::signing_hash(hash, keychain.user_address);
        let key_id = self.recover(signing_hash, keychain.signature.to_bytes())?;
        Ok((
            keychain.user_address,
            key_id,
            keychain.signature.signature_type() as u8,
        ))
    }
}

fn invalid_format() -> TempoPrecompileError {
    TempoPrecompileError::Revert(ISignatureVerifier::InvalidFormat {}.abi_encode().into())
}

impl ContractStorage for SignatureVerifier {
    #[inline]
    fn address(&self) -> Address {
        self.address
    }

    #[inline]
    fn storage(&self) -> &StorageCtx {
        &self.storage
    }

    #[inline]
    fn storage_mut(&mut self) -> &mut StorageCtx {
        &mut self.storage
    }
}

// ===========================================================================
// Dispatch
// ===========================================================================

/// Selectors gated by `#[schedule(since = ...)]` in official `signature_verifier/dispatch.rs`.
/// Checked before ABI decode, so they return `UnknownFunctionSelector` before activation.
const SCHEDULED_SELECTORS: &[([u8; 4], TempoHardfork)] = &[
    (
        ISignatureVerifier::verifyConfigurableAccountCall::SELECTOR,
        TempoHardfork::T14,
    ),
    (
        ISignatureVerifier::verifyKeychainCall::SELECTOR,
        TempoHardfork::T6,
    ),
    (
        ISignatureVerifier::verifyKeychainAdminCall::SELECTOR,
        TempoHardfork::T6,
    ),
];

impl Precompile for SignatureVerifier {
    fn call(&mut self, calldata: &[u8], _msg_sender: Address) -> PrecompileResult {
        // Defense in depth: registration in extend_tempo_precompiles already gates
        // on spec.is_t3(), but reject again at dispatch time to catch any caller
        // that bypassed the lookup (e.g. tests).
        if !self.storage.spec().is_t3() {
            let selector: [u8; 4] = if calldata.len() >= 4 {
                calldata[..4].try_into().expect("4-byte slice")
            } else {
                [0; 4]
            };
            return unknown_selector(selector, 0);
        }

        if self.storage.deduct_gas(input_cost(calldata.len())).is_err() {
            // Reservoir is filled in by `tempo_precompile!` from the call input.
            return Ok(PrecompileOutput::halt(PrecompileHalt::OutOfGas, 0));
        }

        if calldata.len() > MAX_CALLDATA_LEN
            && !(self.storage.spec().is_t14()
                && [
                    ISignatureVerifier::verifyConfigurableAccountCall::SELECTOR,
                    ISignatureVerifier::verifyKeychainCall::SELECTOR,
                ]
                .iter()
                .any(|selector| calldata.starts_with(selector)))
        {
            return Ok(revm::precompile::PrecompileOutput::revert(
                self.storage.gas_used(),
                ISignatureVerifier::InvalidFormat {}.abi_encode().into(),
                0,
            ));
        }

        let spec = self.storage.spec();
        dispatch_call(
            calldata,
            |selector| {
                ISignatureVerifier::ISignatureVerifierCalls::valid_selector(selector)
                    && SCHEDULED_SELECTORS
                        .iter()
                        .all(|&(gated, since)| gated != selector || spec >= since)
            },
            |data| {
                crate::tempo::precompile::decode_precompile_call::<
                    ISignatureVerifier::ISignatureVerifierCalls,
                >(data, StorageCtx.spec())
            },
            |call| match call {
                ISignatureVerifier::ISignatureVerifierCalls::verifyConfigurableAccount(c) => {
                    view(c, |c| {
                        self.verify_configurable_account(c.account, c.hash, &c.signature)
                    })
                }
                ISignatureVerifier::ISignatureVerifierCalls::recover(c) => {
                    view(c, |c| self.recover(c.hash, c.signature))
                }
                ISignatureVerifier::ISignatureVerifierCalls::verify(c) => {
                    view(c, |c| self.verify(c.signer, c.hash, c.signature))
                }
                ISignatureVerifier::ISignatureVerifierCalls::verifyKeychain(c) => {
                    view(c, |c| self.verify_keychain(c.account, c.hash, c.signature))
                }
                ISignatureVerifier::ISignatureVerifierCalls::verifyKeychainAdmin(c) => {
                    view(c, |c| self.verify_keychain_admin(c.account, c.hash, c.signature))
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tempo::fee_payer::{KeychainVersion, P256SignatureWithPreHash};
    use crate::tempo::hardfork::TempoHardfork;
    use crate::tempo::precompile::account_keychain::AuthorizedKey;
    use crate::tempo::precompile::storage::with_read_only_storage_ctx;
    use crate::tempo::precompile::storage_types::Handler;
    use crate::tempo::precompile::test_utils::TestStorageProvider;
    use crate::tempo::precompile::UnknownFunctionSelector;
    use alloy::primitives::{FixedBytes, Signature};
    use alloy::sol_types::{SolCall, SolError};
    use revm::database::EmptyDB;

    fn run_with_spec<F: FnOnce() -> R, R>(spec: TempoHardfork, f: F) -> R {
        // Stateless precompile — EmptyDB is fine.
        with_read_only_storage_ctx(&EmptyDB::default(), spec, 4217, f)
    }

    #[test]
    fn pre_t3_call_returns_unknown_selector() {
        let calldata = ISignatureVerifier::recoverCall {
            hash: B256::ZERO,
            signature: Bytes::from(vec![0u8; 65]),
        }
        .abi_encode();

        let result = run_with_spec(TempoHardfork::T2, || {
            SignatureVerifier::new().call(&calldata, Address::ZERO)
        });

        let output = result.expect("precompile call returns Ok");
        assert!(output.status.is_revert(), "pre-T3 must revert");
    }

    #[test]
    fn review_signature_verifier_rejects_high_s_with_invalid_signature() {
        use alloy::primitives::U256;
        let high_s: U256 = "0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364140"
            .parse()
            .unwrap();
        for high in [false, true] {
            let signature = Signature::new(U256::ONE, if high { high_s } else { U256::ONE }, high);
            let calldata = ISignatureVerifier::recoverCall {
                hash: B256::ZERO,
                signature: PrimitiveSignature::Secp256k1(signature).to_bytes(),
            }
            .abi_encode();
            let output = run_with_spec(TempoHardfork::T3, || {
                SignatureVerifier::new().call(&calldata, Address::ZERO)
            })
            .unwrap();
            assert_eq!(output.status.is_revert(), high);
            if high {
                assert_eq!(
                    output.bytes.as_ref(),
                    ISignatureVerifier::InvalidSignature {}.abi_encode()
                );
            } else {
                assert_eq!(output.bytes.len(), 32);
            }
        }
    }

    #[test]
    fn t3_recover_secp256k1_parses_test_signature() {
        // `Signature::test_signature()` is a placeholder with r=1, s=1, v=0 — it
        // parses as a well-formed secp256k1 signature but does not recover any
        // real signer. We just verify the precompile accepts the 65-byte wire
        // format and reports a deterministic outcome (no panic, no OOG).
        let sig = PrimitiveSignature::Secp256k1(Signature::test_signature()).to_bytes();
        let calldata = ISignatureVerifier::recoverCall {
            hash: B256::from([0xAA; 32]),
            signature: sig,
        }
        .abi_encode();

        let result = run_with_spec(TempoHardfork::T3, || {
            SignatureVerifier::new().call(&calldata, Address::ZERO)
        });

        // Must not panic / OOG. Outcome is either a valid recovery or an
        // InvalidSignature revert — both are acceptable.
        let _output = result.expect("precompile call returns Ok");
    }

    #[test]
    fn t3_oversized_calldata_rejected() {
        let calldata = vec![0u8; MAX_CALLDATA_LEN + 1];

        let result = run_with_spec(TempoHardfork::T3, || {
            SignatureVerifier::new().call(&calldata, Address::ZERO)
        });

        let output = result.expect("oversized call returns an ABI revert");
        assert!(output.status.is_revert());
        assert_eq!(&output.bytes[..4], &ISignatureVerifier::InvalidFormat::SELECTOR);
    }

    #[test]
    fn keychain_selectors_are_gated_at_t6() {
        let call = ISignatureVerifier::verifyKeychainCall {
            account: Address::repeat_byte(1),
            hash: B256::ZERO,
            signature: Bytes::new(),
        };
        let result = run_with_spec(TempoHardfork::T5, || {
            SignatureVerifier::new().call(&call.abi_encode(), Address::ZERO)
        })
        .unwrap();
        assert!(result.status.is_revert());
        let error = UnknownFunctionSelector::abi_decode(&result.bytes).unwrap();
        assert_eq!(
            error.selector,
            FixedBytes::new(ISignatureVerifier::verifyKeychainCall::SELECTOR)
        );
    }

    #[test]
    fn t14_quorum_verification_checks_current_commitment_and_prices_first_use() -> Result<()> {
        use crate::tempo::commitment;
        use tempo_primitives::transaction::{
            configurable_account_digest, ConfigurableAccountConfig, ConfigurableAccountOwner,
            KeychainSignature as OfficialKeychain, PrimitiveSignature as Primitive,
        };
        let owner = k256::ecdsa::SigningKey::from_slice(&[0x23; 32]).unwrap();
        let config = ConfigurableAccountConfig {
            salt: B256::repeat_byte(0x42),
            version: 0,
            threshold: 1,
            owners: vec![ConfigurableAccountOwner {
                owner: Address::from_public_key(owner.verifying_key()),
                weight: 1,
            }],
        };
        let account = config.derive_account().unwrap();
        let hash = B256::repeat_byte(7);
        let sign = |inner| {
            let digest = configurable_account_digest(inner, account, 0);
            let sig = owner
                .sign_prehash_recoverable(digest.as_slice())
                .unwrap()
                .into();
            ConfigurableAccountSignature::try_new(
                account,
                config.clone(),
                vec![Primitive::Secp256k1(sig)],
            )
            .unwrap()
        };
        let witness = sign(hash);
        let raw = OfficialSignature::ConfigurableAccount(witness.clone()).to_bytes();
        let parent = Address::repeat_byte(0x51);
        let delegate = sign(KeychainSignature::signing_hash(hash, parent));
        let grant_use =
            OfficialSignature::Keychain(OfficialKeychain::new(parent, delegate)).to_bytes();
        let mut provider = TestStorageProvider::new(TempoHardfork::T14);
        let _scope = commitment::enter(|_| Ok(B256::ZERO));
        StorageCtx::enter(&mut provider, || {
            let mut verifier = SignatureVerifier::new();
            let start = StorageCtx.gas_used();
            assert!(verifier.verify_configurable_account(account, hash, &raw)?);
            assert_eq!(
                StorageCtx.gas_used() - start,
                witness.verification_gas().unwrap() + config.derivation_gas().unwrap()
            );
            assert_eq!(commitment::read(account).unwrap(), B256::ZERO);
            let mut keychain = AccountKeychain::new();
            keychain.keys[parent][account].write(AuthorizedKey {
                signature_type: 0,
                expiry: u64::MAX,
                ..Default::default()
            })?;
            assert!(!verifier.verify_keychain(parent, hash, grant_use.clone())?);
            // A migrated delegate can spend its old primitive grant with its new quorum.
            commitment::write(account, witness.config_commitment()).unwrap();
            StorageCtx.set_code(
                account,
                revm::state::Bytecode::new_legacy(Bytes::from_static(&[0xef])),
            )?;
            let start = StorageCtx.gas_used();
            assert!(verifier.verify_configurable_account(account, hash, &raw)?);
            assert_eq!(
                StorageCtx.gas_used() - start,
                witness.verification_gas().unwrap()
            );
            assert!(verifier.verify_keychain(parent, hash, grant_use.clone())?);
            assert_eq!(
                verifier.verify_keychain_admin(parent, hash, grant_use),
                Err(invalid_format())
            );
            assert_eq!(
                verifier.verify_configurable_account(account, B256::ZERO, &raw),
                Err(TempoPrecompileError::Revert(
                    ISignatureVerifier::InvalidSignature {}.abi_encode().into()
                ))
            );
            commitment::write(account, B256::repeat_byte(1)).unwrap();
            assert!(!verifier.verify_configurable_account(account, hash, &raw)?);
            Ok(())
        })
    }

    #[test]
    fn t14_old_admin_can_spend_but_cannot_manage_keys() -> Result<()> {
        use super::super::account_keychain::IAccountKeychain as Keys;
        let account = Address::repeat_byte(0x56);
        let key = Address::repeat_byte(0x57);
        let mut provider = TestStorageProvider::new(TempoHardfork::T13);
        StorageCtx::enter(&mut provider, || {
            let mut keychain = AccountKeychain::new();
            keychain.set_tx_origin(account)?;
            keychain.authorize_admin_key_authorization(
                account,
                key,
                Keys::SignatureType::Secp256k1,
                None,
            )?;
            assert!(keychain.is_admin_key(account, key)?);
            keychain.set_transaction_key(key)
        })?;
        provider.set_spec(TempoHardfork::T14);
        let _scope = crate::tempo::commitment::enter(|_| Ok(B256::ZERO));
        StorageCtx::enter(&mut provider, || {
            let mut keychain = AccountKeychain::new();
            assert!(!keychain.is_admin_key(account, key)?);
            assert!(keychain.is_active_key(account, key)?);
            let burn = Keys::burnKeyAuthorizationWitnessCall {
                witness: B256::repeat_byte(1),
            }
            .abi_encode();
            assert_eq!(
                keychain.call(&burn, account).unwrap().bytes,
                Keys::UnauthorizedCaller {}.abi_encode()
            );
            let admin = Keys::authorizeAdminKeyCall {
                keyId: Address::repeat_byte(0x58),
                signatureType: Keys::SignatureType::Secp256k1,
                witness: B256::ZERO,
            }
            .abi_encode();
            assert!(keychain
                .call(&admin, account)
                .unwrap()
                .bytes
                .starts_with(&UnknownFunctionSelector::SELECTOR));
            assert_eq!(
                keychain.authorize_admin_key_authorization(
                    account,
                    key,
                    Keys::SignatureType::Secp256k1,
                    None
                ),
                Err(TempoPrecompileError::Revert(
                    Keys::InvalidKeyId {}.abi_encode().into()
                ))
            );
            assert!(keychain.is_admin_key(account, account)?);
            crate::tempo::commitment::write(account, B256::repeat_byte(1)).unwrap();
            assert!(!keychain.is_admin_key(account, account)?);
            Ok(())
        })
    }

    #[test]
    fn t6_verifies_active_and_admin_keychain_signatures() {
        use p256::ecdsa::{
            signature::hazmat::PrehashSigner, Signature as P256Signature, SigningKey,
        };
        use p256::elliptic_curve::rand_core::OsRng;

        let account = Address::repeat_byte(0x61);
        let hash = B256::repeat_byte(0x62);
        let signing_key = SigningKey::random(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let encoded = verifying_key.to_encoded_point(false);
        let pub_key_x = B256::from_slice(encoded.x().unwrap());
        let pub_key_y = B256::from_slice(encoded.y().unwrap());
        let signing_hash = KeychainSignature::signing_hash(hash, account);
        let signature: P256Signature = signing_key
            .sign_prehash(signing_hash.as_slice())
            .unwrap();
        let signature = signature.normalize_s().unwrap_or(signature);
        let primitive = PrimitiveSignature::P256(P256SignatureWithPreHash {
            r: B256::from_slice(&signature.r().to_bytes()),
            s: B256::from_slice(&signature.s().to_bytes()),
            pub_key_x,
            pub_key_y,
            pre_hash: false,
        });
        let key_id = primitive.recover_signer(&signing_hash).unwrap();
        let encoded_signature = TempoSignature::Keychain(KeychainSignature::new(
            account,
            primitive.clone(),
        ))
        .to_bytes();
        let mut provider = TestStorageProvider::new(TempoHardfork::T6);

        StorageCtx::enter(&mut provider, || -> Result<()> {
            let mut keychain = AccountKeychain::new();
            keychain.keys[account][key_id].write(AuthorizedKey {
                signature_type: 1,
                expiry: u64::MAX,
                enforce_limits: false,
                is_revoked: false,
                is_admin: false,
            })?;

            let mut verifier = SignatureVerifier::new();
            assert!(verifier.verify_keychain(account, hash, encoded_signature.clone())?);
            assert!(!verifier.verify_keychain_admin(
                account,
                hash,
                encoded_signature.clone()
            )?);
            assert!(!verifier.verify_keychain(
                Address::repeat_byte(0x63),
                hash,
                encoded_signature.clone()
            )?);

            let existing_key = keychain.keys[account][key_id].read()?;
            keychain.keys[account][key_id].write(AuthorizedKey {
                is_admin: true,
                ..existing_key
            })?;
            assert!(verifier.verify_keychain_admin(
                account,
                hash,
                encoded_signature.clone()
            )?);

            let legacy = TempoSignature::Keychain(crate::tempo::fee_payer::KeychainSignature {
                user_address: account,
                signature: primitive,
                version: KeychainVersion::V1,
            })
            .to_bytes();
            assert!(verifier.verify_keychain(account, hash, legacy).is_err());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn t3_invalid_format_signature_reverts() {
        let calldata = ISignatureVerifier::recoverCall {
            hash: B256::ZERO,
            signature: Bytes::from(vec![0u8; 13]), // not 65, not a valid type-prefixed length
        }
        .abi_encode();

        let result = run_with_spec(TempoHardfork::T3, || {
            SignatureVerifier::new().call(&calldata, Address::ZERO)
        });

        let output = result.expect("precompile call returns Ok");
        assert!(output.status.is_revert(), "invalid sig format must revert");
        // Revert data should be the InvalidFormat selector.
        let invalid_format_selector = ISignatureVerifier::InvalidFormat::SELECTOR;
        assert_eq!(&output.bytes[..4], &invalid_format_selector);
    }

    #[test]
    fn t3_short_calldata_revert() {
        // <4 bytes -> dispatch_call returns generic revert.
        let result = run_with_spec(TempoHardfork::T3, || {
            SignatureVerifier::new().call(&[0u8; 3], Address::ZERO)
        });
        let output = result.expect("precompile call returns Ok");
        assert!(output.status.is_revert());
    }

    #[test]
    fn t3_p256_verify_round_trip() {
        use p256::ecdsa::{
            signature::hazmat::PrehashSigner, Signature as P256Signature, SigningKey,
        };
        use p256::elliptic_curve::rand_core::OsRng;

        let signing_key = SigningKey::random(&mut OsRng);
        let verifying_key = signing_key.verifying_key();
        let encoded = verifying_key.to_encoded_point(false);
        let pub_key_x = B256::from_slice(encoded.x().unwrap());
        let pub_key_y = B256::from_slice(encoded.y().unwrap());

        let hash = B256::from([0xBB; 32]);
        let sig: P256Signature = signing_key.sign_prehash(hash.as_slice()).unwrap();
        let normalized = sig.normalize_s().unwrap_or(sig);
        let r = B256::from_slice(&normalized.r().to_bytes());
        let s = B256::from_slice(&normalized.s().to_bytes());

        let primitive = PrimitiveSignature::P256(P256SignatureWithPreHash {
            r,
            s,
            pub_key_x,
            pub_key_y,
            pre_hash: false,
        });
        let expected_signer = primitive.recover_signer(&hash).expect("self-recover");

        let calldata = ISignatureVerifier::verifyCall {
            signer: expected_signer,
            hash,
            signature: primitive.to_bytes(),
        }
        .abi_encode();

        let result = run_with_spec(TempoHardfork::T3, || {
            SignatureVerifier::new().call(&calldata, Address::ZERO)
        });
        let output = result.expect("precompile call ok");
        assert!(output.is_success(), "verify with correct signer must succeed");

        let returns = ISignatureVerifier::verifyCall::abi_decode_returns(&output.bytes)
            .expect("decode verify return");
        assert!(returns, "verify must return true for correct signer");
    }

    #[test]
    fn keychain_selectors_reject_malformed_calldata_before_t6() {
        for selector in [
            ISignatureVerifier::verifyKeychainCall::SELECTOR,
            ISignatureVerifier::verifyKeychainAdminCall::SELECTOR,
        ] {
            let calldata = [selector.as_slice(), &[0xff; 10]].concat();
            let output = run_with_spec(TempoHardfork::T5, || {
                SignatureVerifier::new().call(&calldata, Address::ZERO)
            })
            .unwrap();
            assert!(output.status.is_revert());
            assert_eq!(
                output.bytes.as_ref(),
                UnknownFunctionSelector {
                    selector: FixedBytes::new(selector),
                }
                .abi_encode()
            );
        }
    }
}
