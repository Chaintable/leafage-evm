use super::*;
use alloy::primitives::{address, bytes, Address, Signature, B256, U256};
use leafage_evm_chains::tempo::{fee_payer as fp, precompile::storage_types::StorageKey};
use revm::{bytecode::Bytecode, database::InMemoryDB, state::AccountInfo};
use serde_json::{json, Value};

const CALLER: Address = address!("1111111111111111111111111111111111111111");
const DELEGATE: Address = address!("1111111111111111111111111111111111111112");
const AUTHORITY: Address = address!("6008858e353d5cdf21b8ae9b6bf248630db38445");
const TOKEN: Address = address!("20c0000000000000000000000000000000000000");

fn block() -> BlockEnv {
    BlockEnv {
        timestamp: U256::from(1_788_743_086u64),
        gas_limit: 100_000_000,
        ..Default::default()
    }
}

fn request() -> Value {
    json!({
        "from":CALLER,"to":TOKEN,"gas":"0xf4240","chainId":"0x1079","nonce":"0x0",
        "maxFeePerGas":"0x0","maxPriorityFeePerGas":"0x0","feeToken":TOKEN,
        "data":"0x70a082310000000000000000000000001111111111111111111111111111111111111111"
    })
}

fn signature() -> Value {
    json!({"r":"0x1","s":"0x1","yParity":"0x0"})
}

#[test]
fn review_high_s_authorization_and_sponsor_are_not_accepted() {
    let high_s = "0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364140";
    let mut auth = authorization();
    auth["signature"]["s"] = json!(high_s);
    auth["signature"]["yParity"] = json!("0x1");
    let mut db = InMemoryDB::default();
    let code = Bytecode::new_legacy(bytes!("602a60005260206000f3"));
    db.insert_account_info(
        DELEGATE,
        AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
    );
    let result = tests::review_api()
        .transact(
            &block(),
            &db,
            tx(
                json!({
                    "from":CALLER,"to":AUTHORITY,"gas":"0x1e8480","aaAuthorizationList":[auth]
                }),
                &db,
            ),
        )
        .unwrap();
    assert!(result.is_success());
    assert!(
        result.output().unwrap().is_empty(),
        "high-S authorization must be skipped"
    );

    let mut json = request();
    json["feePayerSignature"] = json!({"r":"0x1","s":high_s,"yParity":"0x1"});
    let error = tests::review_api()
        .create_txn_env(
            &Default::default(),
            &block(),
            serde_json::from_value(json).unwrap(),
            &db,
            4217,
        )
        .unwrap_err();
    assert!(error
        .message()
        .contains("fee payer signature recovery failed"));
}

fn authorization() -> Value {
    let mut signature = signature();
    signature["type"] = json!("secp256k1");
    json!({"chainId":"0x0","address":DELEGATE,"nonce":"0x0","signature":signature})
}

fn tx(request: Value, db: &InMemoryDB) -> TempoTxEnv {
    tests::review_api()
        .create_txn_env(
            &Default::default(),
            &block(),
            serde_json::from_value(request).unwrap(),
            db,
            4217,
        )
        .unwrap()
}

#[test]
fn review_sponsor_warms_its_own_balance_and_controls_allowance() {
    let api = tests::review_api();
    let mut db = InMemoryDB::default();
    let marker = Bytecode::new_legacy(bytes!("ef"));
    db.insert_account_info(
        TOKEN,
        AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), marker),
    );
    db.insert_account_storage(TOKEN, CALLER.mapping_slot(U256::from(9)), U256::from(2500))
        .unwrap();
    let mut json = request();
    let plain = api.transact(&block(), &db, tx(json.clone(), &db)).unwrap();
    assert_eq!(plain.gas().tx_gas_used(), 271_644);
    json["feePayerSignature"] = signature();
    // A signed sponsor takes precedence over the nonstandard legacy override.
    json["feePayer"] = json!(CALLER);
    let sponsored = tx(json.clone(), &db);
    let payer = sponsored.tempo_fields.as_ref().unwrap().fee_payer.unwrap();
    assert_ne!(payer, CALLER);
    let result = api.transact(&block(), &db, sponsored).unwrap();
    assert_eq!(result.gas().tx_gas_used(), 273_644);
    assert_eq!(result.output(), plain.output());

    json["maxFeePerGas"] = json!("0xe8d4a51000"); // 1e12
    let request: CallRequest = serde_json::from_value(json).unwrap();
    let sponsored = api
        .create_txn_env(&Default::default(), &block(), request.clone(), &db, 4217)
        .unwrap();
    let payer = sponsored.tempo_fields.as_ref().unwrap().fee_payer.unwrap();
    db.insert_account_storage(
        TOKEN,
        payer.mapping_slot(U256::from(9)),
        U256::from(123_456),
    )
    .unwrap();
    assert_eq!(
        api.gas_allowance(&request, &sponsored, &db, &block())
            .unwrap(),
        123_456
    );
}

#[test]
fn review_sponsor_hash_commits_to_original_complete_request() {
    let mut json = request();
    json["nonce"] = json!("0x7");
    json["maxFeePerGas"] = json!("0x64");
    json["maxPriorityFeePerGas"] = json!("0x2");
    json["nonceKey"] = json!("0x8");
    json["validAfter"] = json!("0x1");
    json["validBefore"] = json!("0xffffffff");
    json["calls"] = json!([{"to":DELEGATE,"value":"0x0","input":"0x1234"}]);
    json["accessList"] = json!([{"address":DELEGATE,"storageKeys":[B256::ZERO]}]);
    json["aaAuthorizationList"] = json!([authorization()]);
    let mut key_signature = signature();
    key_signature["type"] = json!("secp256k1");
    json["keyAuthorization"] = json!({
        "chainId":"0x1079","keyType":"p256","keyId":DELEGATE,
        "expiry":"0xffffffff","limits":[],"signature":key_signature
    });
    json["feePayerSignature"] = signature();
    let original: CallRequest = serde_json::from_value(json.clone()).unwrap();
    let signed_auth: fp::TempoSignedAuthorization =
        serde_json::from_value(authorization()).unwrap();
    let key_authorization = fp::SignedKeyAuthorization {
        authorization: fp::KeyAuthorization {
            chain_id: 4217,
            key_type: fp::SignatureType::P256,
            key_id: DELEGATE,
            expiry: Some(0xffffffff),
            limits: Some(vec![]),
            allowed_calls: None,
            witness: None,
            is_admin: false,
            account: None,
        },
        signature: fp::PrimitiveSignature::Secp256k1(serde_json::from_value(signature()).unwrap()).into(),
    };
    let expected = fp::recover_fee_payer(
        &serde_json::from_value(signature()).unwrap(),
        4217,
        2,
        100,
        1_000_000,
        &[
            fp::Call {
                to: Some(DELEGATE),
                value: U256::ZERO,
                input: bytes!("1234"),
            },
            fp::Call {
                to: Some(TOKEN),
                value: U256::ZERO,
                input: original.input.clone().into_input().unwrap(),
            },
        ],
        &original.access_list.clone().unwrap(),
        U256::from(8),
        7,
        Some(0xffffffff),
        Some(1),
        Some(TOKEN),
        CALLER,
        &[signed_auth],
        Some(&key_authorization),
    )
    .unwrap();
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        CALLER,
        AccountInfo {
            nonce: 99,
            ..Default::default()
        },
    );
    let resolved = tx(json.clone(), &db)
        .tempo_fields
        .unwrap()
        .fee_payer
        .unwrap();
    assert_eq!(resolved, expected);
    for field in [
        "calls",
        "accessList",
        "aaAuthorizationList",
        "keyAuthorization",
        "to",
    ] {
        let mut modified = json.clone();
        modified.as_object_mut().unwrap().remove(field);
        assert_ne!(
            tx(modified, &db).tempo_fields.unwrap().fee_payer.unwrap(),
            expected,
            "{field}"
        );
    }
    json.as_object_mut().unwrap().remove("nonceKey");
    let normalized = tx(json.clone(), &db);
    assert_eq!(normalized.base.nonce, 99);
    assert_eq!(
        normalized.tempo_fields.unwrap().fee_payer,
        tx(json, &InMemoryDB::default())
            .tempo_fields
            .unwrap()
            .fee_payer,
        "state-derived simulation nonce must not change the signed payer"
    );
}

#[test]
fn review_self_sponsorship_gate_and_incomplete_requests() {
    let signer = k256::ecdsa::SigningKey::from_slice(&[1u8; 32]).unwrap();
    let caller = Address::from_public_key(signer.verifying_key());
    let hash = fp::fee_payer_signature_hash(
        4217,
        0,
        0,
        1_000_000,
        &[fp::Call {
            to: Some(DELEGATE),
            value: U256::ZERO,
            input: Default::default(),
        }],
        &Default::default(),
        U256::ZERO,
        0,
        None,
        None,
        None,
        caller,
        &[],
        None,
    );
    let signature: Signature = signer
        .sign_prehash_recoverable(hash.as_slice())
        .unwrap()
        .into();
    let json = json!({
        "from":caller,"to":DELEGATE,"gas":"0xf4240","nonce":"0x0",
        "maxFeePerGas":"0x0","maxPriorityFeePerGas":"0x0","feePayerSignature":signature
    });
    let request: CallRequest = serde_json::from_value(json.clone()).unwrap();
    let extension: TempoCallExtension = request.other.deserialize_as().unwrap();
    assert_eq!(
        resolve_fee_payer(4217, &request, &extension, &[], None, TempoHardfork::T1C).unwrap(),
        Some(caller)
    );
    assert!(resolve_fee_payer(4217, &request, &extension, &[], None, TempoHardfork::T2)
        .unwrap_err()
        .message()
        .contains("cannot resolve to sender"));
    // A missing nonce is not incomplete: create_txn_env fills the state nonce first.
    for field in ["gas", "maxFeePerGas", "maxPriorityFeePerGas", "to"] {
        let mut incomplete = json.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        let request = serde_json::from_value(incomplete).unwrap();
        assert!(
            resolve_fee_payer(4217, &request, &extension, &[], None, TempoHardfork::T1C).is_err(),
            "{field}"
        );
    }
    let mut bad = extension;
    bad.fee_payer_signature = Some(Signature::new(U256::ZERO, U256::ZERO, false));
    assert!(resolve_fee_payer(4217, &request, &bad, &[], None, TempoHardfork::T1C).is_err());
}

#[test]
fn review_pre_t5_signed_witness_is_rejected_by_execution() {
    let signer = k256::ecdsa::SigningKey::from_slice(&[1u8; 32]).unwrap();
    let caller = Address::from_public_key(signer.verifying_key());
    let witness = B256::repeat_byte(0x53);
    let hash = fp::KeyAuthorization {
        chain_id: 4217,
        key_type: fp::SignatureType::P256,
        key_id: DELEGATE,
        expiry: None,
        limits: None,
        allowed_calls: None,
        witness: Some(witness),
        is_admin: false,
        account: None,
    }
    .signature_hash();
    let signature: Signature = signer
        .sign_prehash_recoverable(hash.as_slice())
        .unwrap()
        .into();
    let mut json = json!({
        "from":caller,"to":DELEGATE,"gas":"0x1e8480",
        "keyAuthorization":{
            "chainId":"0x1079","keyType":"p256","keyId":DELEGATE,"witness":witness,
            "signature":{
                "type":"secp256k1","r":signature.r(),"s":signature.s(),
                "yParity":if signature.v() { "0x1" } else { "0x0" }
            }
        }
    });
    let mut block = block();
    block.timestamp = U256::from(1_780_000_000u64); // T4
    let api = tests::review_api();
    let db = InMemoryDB::default();
    // The official handler validates signed authorizations; the RPC layer does not.
    let tx = api
        .create_txn_env(
            &Default::default(),
            &block,
            serde_json::from_value(json.clone()).unwrap(),
            &db,
            4217,
        )
        .unwrap();
    let error = api.transact(&block, &db, tx).unwrap_err().to_rpc_error();
    // Writer output on lihe-dev.
    assert_eq!(error.code(), -32603, "{error:?}");
    assert_eq!(
        error.message(),
        "Revm error: keychain validation failed: key authorization witnesses are not active before T5"
    );
    // The signature-less gas-only shape never reaches the handler check.
    json["keyAuthorization"]
        .as_object_mut()
        .unwrap()
        .remove("signature");
    let error = api
        .create_txn_env(
            &Default::default(),
            &block,
            serde_json::from_value(json).unwrap(),
            &db,
            4217,
        )
        .unwrap_err();
    assert_eq!(error.code(), -32602);
}

/// Writer validates a signed key authorization in a fixed order
/// (handler.rs:1838-2023): root signer, then chain ID, then the T5 witness gate.
#[test]
fn review_key_authorization_errors_follow_writer_order() {
    let root = k256::ecdsa::SigningKey::from_slice(&[1u8; 32]).unwrap();
    let caller = Address::from_public_key(root.verifying_key());
    let other = k256::ecdsa::SigningKey::from_slice(&[2u8; 32]).unwrap();
    let other_address = Address::from_public_key(other.verifying_key());
    let witness = B256::repeat_byte(0x53);
    let mut block = block();
    block.timestamp = U256::from(1_780_000_000u64); // T4
    let api = tests::review_api();
    let db = InMemoryDB::default();
    for (signer, chain_id, expected) in [
        (
            &root,
            1u64,
            "Revm error: KeyAuthorization chain_id mismatch: expected 4217, got 1".to_string(),
        ),
        (
            &other,
            1,
            format!(
                "Revm error: KeyAuthorization must be signed by root account {caller}, but was signed by {other_address}"
            ),
        ),
    ] {
        let hash = fp::KeyAuthorization {
            chain_id,
            key_type: fp::SignatureType::P256,
            key_id: DELEGATE,
            expiry: None,
            limits: None,
            allowed_calls: None,
            witness: Some(witness),
            is_admin: false,
            account: None,
        }
        .signature_hash();
        let signature: Signature = signer
            .sign_prehash_recoverable(hash.as_slice())
            .unwrap()
            .into();
        let request = json!({
            "from":caller,"to":DELEGATE,"gas":"0x1e8480",
            "keyAuthorization":{
                "chainId":format!("{chain_id:#x}"),"keyType":"p256","keyId":DELEGATE,
                "witness":witness,
                "signature":{
                    "type":"secp256k1","r":signature.r(),"s":signature.s(),
                    "yParity":if signature.v() { "0x1" } else { "0x0" }
                }
            }
        });
        let tx = api
            .create_txn_env(
                &Default::default(),
                &block,
                serde_json::from_value(request).unwrap(),
                &db,
                4217,
            )
            .unwrap();
        let error = api.transact(&block, &db, tx).unwrap_err().to_rpc_error();
        assert_eq!(error.code(), -32603, "{error:?}");
        assert_eq!(error.message(), expected);
    }
}

#[test]
fn review_missing_sponsor_nonce_uses_state_nonce() {
    use leafage_evm_chains::tempo::precompile::NONCE_PRECOMPILE_ADDRESS;
    let sponsor = k256::ecdsa::SigningKey::from_slice(&[2u8; 32]).unwrap();
    let payer = Address::from_public_key(sponsor.verifying_key());
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        CALLER,
        AccountInfo {
            nonce: 7,
            ..Default::default()
        },
    );
    db.insert_account_storage(
        NONCE_PRECOMPILE_ADDRESS,
        U256::from(8).mapping_slot(CALLER.mapping_slot(U256::ZERO)),
        U256::from(3),
    )
    .unwrap();
    // Account nonce, 2D NonceManager nonce and expiring nonce, as the sponsor signed them.
    for (nonce_key, nonce) in [(U256::ZERO, 7), (U256::from(8), 3), (U256::MAX, 0)] {
        let hash = fp::fee_payer_signature_hash(
            4217,
            0,
            0,
            1_000_000,
            &[fp::Call {
                to: Some(DELEGATE),
                value: U256::ZERO,
                input: Default::default(),
            }],
            &Default::default(),
            nonce_key,
            nonce,
            None,
            None,
            None,
            CALLER,
            &[],
            None,
        );
        let signature: Signature = sponsor
            .sign_prehash_recoverable(hash.as_slice())
            .unwrap()
            .into();
        let mut json = json!({
            "from":CALLER,"to":DELEGATE,"gas":"0xf4240",
            "maxFeePerGas":"0x0","maxPriorityFeePerGas":"0x0","feePayerSignature":signature
        });
        if !nonce_key.is_zero() {
            json["nonceKey"] = json!(nonce_key);
        }
        let fields = tx(json, &db).tempo_fields.unwrap();
        assert_eq!(fields.fee_payer, Some(payer), "nonceKey {nonce_key}");
    }
}

#[test]
fn review_signed_authorizations_skip_invalid_recovery_nonce_chain_and_code() {
    let api = tests::review_api();
    for case in [
        "valid",
        "invalid-signature",
        "wrong-chain",
        "wrong-nonce",
        "has-code",
        "keychain",
    ] {
        let mut auth = authorization();
        // Signature must win over forged legacy hints.
        auth["authority"] = json!(AUTHORITY);
        auth["sigType"] = json!("webAuthn");
        auth["isKeychain"] = json!(true);
        let mut db = InMemoryDB::default();
        let code = Bytecode::new_legacy(bytes!("602a60005260206000f3"));
        db.insert_account_info(
            DELEGATE,
            AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
        );
        match case {
            "invalid-signature" => auth["signature"]["r"] = json!("0x0"),
            "wrong-chain" => auth["chainId"] = json!("0x1"),
            "wrong-nonce" => db.insert_account_info(
                AUTHORITY,
                AccountInfo {
                    nonce: 1,
                    ..Default::default()
                },
            ),
            "has-code" => {
                let code = Bytecode::new_legacy(bytes!("00"));
                db.insert_account_info(
                    AUTHORITY,
                    AccountInfo::new(U256::ZERO, 0, code.hash_slow(), code),
                );
            }
            "keychain" => {
                auth["signature"] =
                    json!({"userAddress":AUTHORITY,"version":"v2","signature":auth["signature"]})
            }
            _ => {}
        }
        let target = if case == "wrong-chain" {
            parse_tempo_authorization(&serde_json::from_value(auth.clone()).unwrap())
                .unwrap()
                .authority
                .unwrap()
        } else {
            AUTHORITY
        };
        let tx = tx(
            json!({"from":CALLER,"to":target,"gas":"0x1e8480","aaAuthorizationList":[auth]}),
            &db,
        );
        let result = api.transact(&block(), &db, tx).unwrap();
        assert!(result.is_success(), "{case}");
        if case == "valid" {
            assert_eq!(
                result.output().unwrap().as_ref(),
                U256::from(42).to_be_bytes::<32>()
            );
        } else {
            assert!(result.output().unwrap().is_empty(), "{case}");
        }
    }
    for missing in ["chainId", "address", "nonce"] {
        let mut auth = authorization();
        auth.as_object_mut().unwrap().remove(missing);
        let value = serde_json::from_value(auth).unwrap();
        assert!(parse_tempo_authorization(&value).is_err(), "{missing}");
    }

    // A nonempty AA list must not fall back to the standard 7702 list even
    // when none of its signatures recover an authority.
    let mut auth = authorization();
    auth["signature"]["r"] = json!("0x0");
    let mut db = InMemoryDB::default();
    let code = Bytecode::new_legacy(bytes!("602a60005260206000f3"));
    db.insert_account_info(
        DELEGATE,
        AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
    );
    let result = api.transact(&block(), &db, tx(json!({
        "from":CALLER,"to":AUTHORITY,"gas":"0x1e8480","aaAuthorizationList":[auth],
        "authorizationList":[{"chainId":"0x0","address":DELEGATE,"nonce":"0x0","r":"0x1","s":"0x1","yParity":"0x0"}]
    }), &db)).unwrap();
    assert!(result.output().unwrap().is_empty());
}

#[test]
fn review_real_authorization_signature_gas_and_keychain_versions() {
    let api = tests::review_api();
    let mut p256 = json!({
        "type":"p256","r":B256::ZERO,"s":B256::ZERO,
        "pubKeyX":B256::ZERO,"pubKeyY":B256::ZERO,"preHash":false
    });
    let mut webauthn = p256.clone();
    webauthn["type"] = json!("webAuthn");
    webauthn["webauthnData"] = json!("0x0001"); // 4 + 16 gas, not a mocked length
    p256.as_object_mut().unwrap().remove("webauthnData");
    let mut baseline = None;
    for (signature, extra) in [
        (authorization()["signature"].clone(), 0),
        (p256.clone(), 5000),
        (webauthn, 5020),
        (
            json!({"userAddress":CALLER,"version":"v2","signature":p256.clone()}),
            8000,
        ),
    ] {
        let mut auth = authorization();
        auth["signature"] = signature;
        let db = InMemoryDB::default();
        let result = api
            .transact(
                &block(),
                &db,
                tx(
                    json!({
                        "from":CALLER,"to":DELEGATE,"gas":"0x1e8480","aaAuthorizationList":[auth]
                    }),
                    &db,
                ),
            )
            .unwrap();
        let base = *baseline.get_or_insert(result.gas().tx_gas_used());
        assert_eq!(result.gas().tx_gas_used(), base + extra);
    }
    for (version, timestamp, accepted) in [
        ("v1", 1_773_327_599, true),
        ("v2", 1_773_327_599, false),
        ("v1", 1_773_327_600, false),
        ("v2", 1_773_327_600, true),
    ] {
        let mut auth = authorization();
        auth["signature"] = json!({"userAddress":CALLER,"version":version,"signature":p256});
        let mut block = block();
        block.timestamp = U256::from(timestamp as u64);
        let db = InMemoryDB::default();
        let request = serde_json::from_value(
            json!({"from":CALLER,"to":DELEGATE,"gas":"0x1e8480","aaAuthorizationList":[auth]}),
        )
        .unwrap();
        let tx = api
            .create_txn_env(&Default::default(), &block, request, &db, 4217)
            .unwrap();
        assert_eq!(
            api.transact(&block, &db, tx).is_ok(),
            accepted,
            "{version}/{timestamp}"
        );
    }
}

#[test]
fn review_malformed_tempo_fields_rejected_only_by_tempo() {
    use crate::api_impl::api_impl::NoneEvmCustomConfig;
    let mainnet = ApiImpl::<_, leafage_evm_types::MainnetSpecId, NoneEvmCustomConfig>::new(
        (),
        revm::context::CfgEnv::new_with_spec(leafage_evm_types::MainnetSpecId::CANCUN),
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
    );
    let db = InMemoryDB::default();
    for (field, value, message) in [
        ("validBefore", json!("0x0"), "expected non-zero quantity"),
        ("keyType", json!("garbage"), "unsupported signature type"),
        ("nonceKey", json!("bad"), ""),
        (
            "aaAuthorizationList",
            json!([{"sigType":"garbage"}]),
            "unsupported signature type",
        ),
        (
            "keyAuthorization",
            json!({"expiry":"0x0"}),
            "expected non-zero quantity",
        ),
    ] {
        let mut json = request();
        json[field] = value;
        let request: CallRequest = serde_json::from_value(json).unwrap();
        let error = tests::review_api()
            .create_txn_env(&Default::default(), &block(), request.clone(), &db, 4217)
            .unwrap_err();
        assert_eq!(
            error.code(),
            jsonrpsee::types::error::INVALID_PARAMS_CODE,
            "{field}"
        );
        assert!(
            error.message().contains(message),
            "{field}: {}",
            error.message()
        );
        // Other chains ignore Tempo-named fields, as they did before Tempo validation.
        mainnet
            .create_txn_env(&Default::default(), &block(), request, &db, 4217)
            .unwrap();
    }
}

fn t14_block() -> BlockEnv {
    BlockEnv {
        timestamp: U256::from(1_796_742_000u64),
        ..block()
    }
}

fn t14_witness(owner: Address) -> Value {
    // RLP [salt=0,version=0,threshold=1,owners=[[owner,1]]].
    let config = format!(
        "0xf83ba0{}8001d7d694{}01",
        "00".repeat(32),
        alloy::hex::encode(owner)
    );
    json!({"config": config, "approvals":[{"owner":owner,"keyType":"secp256k1"}]})
}

fn t14_tx(request: Value, db: &InMemoryDB) -> RpcResult<TempoTxEnv> {
    tests::review_api().create_txn_env(
        &Default::default(),
        &t14_block(),
        serde_json::from_value(request).unwrap(),
        db,
        4217,
    )
}

#[test]
fn t14_attached_configurable_grant_checks_real_approvals_and_keeps_sponsor_bytes() {
    let owner = k256::ecdsa::SigningKey::from_slice(&[3; 32]).unwrap();
    let owner_address = Address::from_public_key(owner.verifying_key());
    let db = InMemoryDB::default();
    let mut request = json!({
        "from":CALLER,"to":TOKEN,"gas":"0x1e8480","chainId":"0x1079","nonce":"0x0",
        "maxFeePerGas":"0x0","maxPriorityFeePerGas":"0x0",
        "keyAuthorization":{"chainId":"0x1079","keyType":"secp256k1","keyId":DELEGATE,
        "signature":{"type":"secp256k1","r":"0x1","s":"0x1","yParity":"0x0"}},
        "keyAuthorizationSimulation": t14_witness(owner_address),
    });
    let mock = t14_tx(request.clone(), &db)
        .unwrap()
        .tempo_fields
        .unwrap()
        .key_auth
        .unwrap()
        .signed_authorization
        .unwrap();
    let sig = mock.signature.configurable().unwrap();
    let encoded = serde_json::to_value(sig).unwrap();
    request
        .as_object_mut()
        .unwrap()
        .remove("keyAuthorizationSimulation");
    request["keyAuthorization"]["signature"] = encoded.clone();
    assert!(t14_tx(request.clone(), &db)
        .unwrap_err()
        .message()
        .contains("invalid configurable account owner signature"));

    let digest = sig.digest(mock.authorization.signature_hash());
    let (signature, parity) = owner.sign_prehash_recoverable(digest.as_slice()).unwrap();
    let signature = Signature::from_signature_and_parity(signature, parity.is_y_odd());
    let mut bytes = alloy::hex::decode(encoded.as_str().unwrap()).unwrap();
    let offset = bytes.len() - 65;
    bytes[offset..].copy_from_slice(&signature.as_bytes());
    request["keyAuthorization"]["signature"] = json!(alloy::hex::encode_prefixed(bytes));
    request["feePayerSignature"] = self::signature();
    use tempo_primitives::transaction::{AccountSignature, KeyAuthorization, SignatureType};
    let writer_signature: AccountSignature =
        serde_json::from_value(request["keyAuthorization"]["signature"].clone()).unwrap();
    let writer_grant = KeyAuthorization::unrestricted(4217, SignatureType::Secp256k1, DELEGATE)
        .into_signed(writer_signature);
    let tx = t14_tx(request, &db).unwrap();
    let fields = tx.tempo_fields.unwrap();
    assert!(fields.has_fee_payer_signature);
    let grant = fields.key_auth.unwrap().signed_authorization.unwrap();
    assert_eq!(grant.recover_signer().unwrap(), CALLER);
    // Construct the writer's signed payload independently of Leafage's fee-payer encoder.
    let reference = tempo_primitives::transaction::TempoTransaction {
        chain_id: 4217,
        gas_limit: 2_000_000,
        calls: vec![tempo_primitives::transaction::Call {
            to: TOKEN.into(),
            value: U256::ZERO,
            input: Default::default(),
        }],
        fee_payer_signature: Some(serde_json::from_value(self::signature()).unwrap()),
        key_authorization: Some(writer_grant),
        ..Default::default()
    };
    assert_eq!(
        fields.fee_payer,
        Some(reference.recover_fee_payer(CALLER).unwrap())
    );
}

#[test]
fn t14_estimation_probes_discard_initial_registration() {
    use leafage_evm_chains::tempo::commitment;
    let db = InMemoryDB::default();
    let witness = t14_witness(DELEGATE);
    let mut args = json!({"from":CALLER,"to":Address::with_last_byte(0x32),"gas":"0x1e8480",
        "configurableAccountSimulation":witness});
    let sig = t14_tx(args.clone(), &db)
        .unwrap()
        .tempo_fields
        .unwrap()
        .configurable_signature
        .unwrap();
    let caller = sig.config().derive_account().unwrap();
    args["from"] = json!(caller);
    let _scope = commitment::enter(|_| Ok(B256::ZERO));
    let api = tests::review_api();
    let mut tx = t14_tx(args, &db).unwrap();
    tx.set_gas_estimation();
    let first = api.transact(&t14_block(), &db, tx.clone()).unwrap();
    assert!(first.is_success(), "{first:?}");
    assert_eq!(commitment::read(caller).unwrap(), B256::ZERO);
    let second = api.transact(&t14_block(), &db, tx).unwrap();
    assert_eq!(first.tx_gas_used(), second.tx_gas_used());
    assert_eq!(commitment::read(caller).unwrap(), B256::ZERO);
}

pub(super) fn t14_registered_request(db: &InMemoryDB) -> (Address, B256, Value) {
    let mut args = json!({
        "from":CALLER,"to":Address::repeat_byte(0x91),"gas":"0x1e8480",
        "configurableAccountSimulation":t14_witness(DELEGATE)
    });
    let sig = t14_tx(args.clone(), db)
        .unwrap()
        .tempo_fields
        .unwrap()
        .configurable_signature
        .unwrap();
    let caller = sig.config().derive_account().unwrap();
    args["from"] = json!(caller);
    (caller, sig.config_commitment(), args)
}

#[test]
fn t14_independent_call_rolls_back_registration_on_panic() {
    use alloy::sol_types::SolCall;
    use leafage_evm_chains::tempo::{commitment, precompile::CONFIGURABLE_ACCOUNT_ADDRESS};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    alloy::sol! { function getConfigCommitment(address account) external view returns (bytes32); }

    let db = InMemoryDB::default();
    let (caller, registered, mut request) = t14_registered_request(&db);
    let target = Address::repeat_byte(0x83);
    request["to"] = json!(CONFIGURABLE_ACCOUNT_ADDRESS);
    request["data"] = json!(alloy::hex::encode_prefixed(
        getConfigCommitmentCall { account: target }.abi_encode()
    ));
    let tx = t14_tx(request, &db).unwrap();
    let _scope = commitment::enter(move |account| {
        if account == target {
            // Check that the panic happens after the EVM installed the registration.
            assert_eq!(commitment::read(caller).unwrap(), registered);
            panic!("injected commitment read panic");
        }
        Ok(B256::ZERO)
    });
    let prior = Address::repeat_byte(0x85);
    let prior_value = B256::with_last_byte(0x41);
    commitment::write(prior, prior_value).unwrap();
    let error = catch_unwind(AssertUnwindSafe(|| {
        tests::review_api().transact(&t14_block(), &db, tx)
    }))
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<&str>(),
        Some(&"injected commitment read panic")
    );
    assert_eq!(commitment::read(caller).unwrap(), B256::ZERO);
    assert_eq!(commitment::read(prior).unwrap(), prior_value);
}

fn t14_commit(
    db: &mut InMemoryDB,
    args: Value,
) -> Result<ExecutionResult<revm::context_interface::result::HaltReason>, String> {
    let tx = t14_tx(args, db).map_err(|err| err.to_string())?;
    tests::review_api()
        .inspect_tx_commit(
            &t14_block(),
            db,
            TracingInspectorConfig::default(),
            |_| (),
            tx,
        )
        .map(|(result, ())| result)
        .map_err(|err| err.to_string())
}

#[test]
fn t14_registration_and_log_survive_reverted_user_batch() {
    use leafage_evm_chains::tempo::{commitment, precompile::CONFIGURABLE_ACCOUNT_ADDRESS};
    let mut db = InMemoryDB::default();
    let (caller, expected, args) = t14_registered_request(&db);
    let revert = Bytecode::new_legacy(bytes!("60006000fd"));
    db.insert_account_info(
        Address::repeat_byte(0x91),
        AccountInfo::new(U256::ZERO, 1, revert.hash_slow(), revert),
    );
    let _scope = commitment::enter(|_| Ok(B256::ZERO));
    let result = t14_commit(&mut db, args).unwrap();
    assert!(
        matches!(result, ExecutionResult::Revert { .. }),
        "{result:?}"
    );
    assert_eq!(commitment::read(caller).unwrap(), expected);
    assert_eq!(
        db.basic_ref(caller).unwrap().unwrap().code_hash,
        alloy::primitives::keccak256([0xef])
    );
    assert_eq!(result.logs().len(), 1);
    let event = &result.logs()[0];
    assert_eq!(event.address, CONFIGURABLE_ACCOUNT_ADDRESS);
    assert_eq!(
        event.topics(),
        &[
            alloy::primitives::keccak256(
                "ConfigurableAccountConfigUpdated(address,bytes32,uint64,uint8,(address,uint8)[])"
            ),
            caller.into_word(),
        ]
    );
}

pub(super) fn t14_rotation(new_owner: Address) -> String {
    use alloy::sol_types::SolCall;

    alloy::sol! {
        struct Owner { address owner; uint8 weight; }
        struct Config { bytes32 salt; uint64 version; uint8 threshold; Owner[] owners; }
        function updateConfig(Config current, uint8 threshold, Owner[] owners);
    }
    alloy::hex::encode_prefixed(
        updateConfigCall {
            current: Config {
                salt: B256::ZERO,
                version: 0,
                threshold: 1,
                owners: vec![Owner {
                    owner: DELEGATE,
                    weight: 1
                }]
            },
            threshold: 1,
            owners: vec![Owner {
                owner: new_owner,
                weight: 1
            }],
        }
        .abi_encode()
    )
}

#[test]
fn t14_committed_rotation_changes_the_next_transactions_witness() {
    use leafage_evm_chains::tempo::{commitment, precompile::CONFIGURABLE_ACCOUNT_ADDRESS};
    let mut db = InMemoryDB::default();
    let (caller, initial, args) = t14_registered_request(&db);
    let new_owner = Address::repeat_byte(0x42);
    let mut rotate = args.clone();
    rotate["to"] = json!(CONFIGURABLE_ACCOUNT_ADDRESS);
    rotate["data"] = json!(t14_rotation(new_owner));
    let _scope = commitment::enter(|_| Ok(B256::ZERO));
    let result = t14_commit(&mut db, rotate).unwrap();
    assert!(result.is_success(), "{result:?}");
    assert_eq!(result.logs().len(), 2);
    let next = commitment::read(caller).unwrap();
    assert_ne!(next, initial);
    let stale_error = t14_commit(&mut db, args.clone()).unwrap_err();
    assert!(
        stale_error.contains("configuration commitment mismatch"),
        "{stale_error}"
    );
    assert_eq!(commitment::read(caller).unwrap(), next);
    let mut refreshed = args;
    let config = format!(
        "0xf83ba0{}0101d7d694{}01",
        "00".repeat(32),
        alloy::hex::encode(new_owner)
    );
    refreshed["configurableAccountSimulation"] =
        json!({"config":config,"approvals":[{"owner":new_owner,"keyType":"secp256k1"}]});
    let result = t14_commit(&mut db, refreshed).unwrap();
    assert!(result.is_success(), "{result:?}");
    assert!(result.logs().is_empty());
    assert_eq!(commitment::read(caller).unwrap(), next);
}

#[test]
fn t14_unsigned_sender_skips_retirement_but_grant_sponsor_and_delegate_do_not() {
    use leafage_evm_chains::tempo::commitment;
    let mut db = InMemoryDB::default();
    let base = request();
    let mut grant_request = base.clone();
    let mut grant_signature = signature();
    grant_signature["type"] = json!("secp256k1");
    grant_request["keyAuthorization"] = json!({
        "chainId":"0x1079","keyType":"secp256k1","keyId":DELEGATE,"signature":grant_signature
    });
    let signer = t14_tx(grant_request.clone(), &db)
        .unwrap()
        .tempo_fields
        .unwrap()
        .key_auth
        .unwrap()
        .signed_authorization
        .unwrap()
        .recover_signer()
        .unwrap();
    grant_request["from"] = json!(signer);

    let mut sponsor_request = base.clone();
    sponsor_request["feePayerSignature"] = signature();
    let payer = t14_tx(sponsor_request.clone(), &db)
        .unwrap()
        .tempo_fields
        .unwrap()
        .fee_payer
        .unwrap();
    let mut delegated = base;
    delegated["keyId"] = json!(DELEGATE);
    for (addr, role, request) in [
        (signer, "a key authorization signer", grant_request),
        (payer, "the fee payer", sponsor_request),
        (DELEGATE, "an access key", delegated),
    ] {
        let _scope = commitment::enter(move |account| {
            Ok(if account == addr {
                B256::repeat_byte(1)
            } else {
                B256::ZERO
            })
        });
        let marker = Bytecode::new_legacy(bytes!("ef"));
        db.insert_account_info(
            addr,
            AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), marker),
        );
        let err = t14_commit(&mut db, request).unwrap_err();
        assert!(
            err.contains(&format!(
                "root key of {addr} is retired and cannot act as {role}"
            )),
            "{err}"
        );
        let plain = json!({"from":addr, "to":Address::repeat_byte(0x93), "gas":"0x1e8480"});
        assert!(t14_commit(&mut db, plain).unwrap().is_success());
    }
}

#[test]
fn t14_webauthn_fee_uses_all_nonzero_mock_authenticator_bytes() {
    let db = InMemoryDB::default();
    let _scope = leafage_evm_chains::tempo::commitment::enter(|_| Ok(B256::ZERO));
    let request = json!({"from":CALLER,"to":Address::repeat_byte(0x91),"gas":"0x1e8480","keyType":"webAuthn","keyData":"0x64"});
    let api = tests::review_api();
    let modern = api
        .transact(&t14_block(), &db, t14_tx(request.clone(), &db).unwrap())
        .unwrap();
    let legacy = api.transact(&block(), &db, tx(request, &db)).unwrap();
    assert!(modern.is_success() && legacy.is_success());
    assert_eq!(modern.tx_gas_used() - legacy.tx_gas_used(), 36 * (16 - 4));
}
