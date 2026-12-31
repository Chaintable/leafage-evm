//! Differential unit tests comparing `op::evm2` directly against `op_revm`
//! across caller balance accounting, `L1BlockInfo` L1 & operator fees/refunds,
//! `0x7E` Deposit Bedrock vs Regolith matrices, precompile caps & error contexts,
//! and pre-Bedrock OVM 2.0 Istanbul/Berlin rules.

use super::*;
use crate::op::legacy::{not_whitelisted_output, whitelist_key, OVM_DEPLOYER_WHITELIST};
use alloy::{
    consensus::{transaction::Recovered, TxEip1559, TxLegacy},
    primitives::{address, Bytes, TxKind, B256, U256},
};
use evm2::{
    bytecode::Bytecode as Evm2Bytecode, env::BlockEnvExt, ethereum::TxEnvelope,
    evm::InMemoryDB as Evm2MemoryDB, AccountInfo as Evm2AccountInfo, EvmFeatures, SpecId, Version,
};
use leafage_evm_types::{evm2::RpcHalt, DebankSingleCallResult, OpSpecId, PreResult};
use op_revm::{
    constants::{
        BASE_FEE_RECIPIENT, ECOTONE_L1_BLOB_BASE_FEE_SLOT, ECOTONE_L1_FEE_SCALARS_SLOT,
        L1_BASE_FEE_SLOT, L1_BLOCK_CONTRACT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT,
        OPERATOR_FEE_SCALARS_SLOT,
    },
    precompiles::OpPrecompiles,
    transaction::deposit::{DepositTransactionParts, DEPOSIT_TRANSACTION_TYPE},
    DefaultOp, OpBuilder, OpTransaction,
};
use revm::{
    bytecode::Bytecode as RevmBytecode,
    context::{BlockEnv as RevmBlockEnv, CfgEnv as RevmCfgEnv, Context as RevmContext, TxEnv},
    database::InMemoryDB as RevmMemoryDB,
    primitives::hardfork::SpecId as RevmSpecId,
    state::AccountInfo as RevmAccountInfo,
    ExecuteCommitEvm, ExecuteEvm,
};

const CALLER: alloy::primitives::Address = address!("1111111111111111111111111111111111111111");
const TARGET: alloy::primitives::Address = address!("2222222222222222222222222222222222222222");
const COINBASE: alloy::primitives::Address = address!("3333333333333333333333333333333333333333");

fn make_rpc_like_evm2(
    op_spec: OpSpecId,
    block: BlockEnvExt,
    db: Evm2MemoryDB,
    balance_check: bool,
    fee_charge: bool,
) -> evm2::Evm<'static, OpEvmTypes> {
    let spec = OpEvm2Spec::Op(op_spec);
    let mut version = Version::new(SpecId::from(spec));
    version.chain_id = 10;
    version
        .features
        .set(EvmFeatures::BALANCE_CHECK, balance_check);
    version.features.set(EvmFeatures::FEE_CHARGE, fee_charge);
    version.features.remove(
        EvmFeatures::EIP3607 | EvmFeatures::BLOCK_GAS_LIMIT_CHECK | EvmFeatures::BASE_FEE_CHECK,
    );
    let config = op_execution_config(spec, version);
    new_op_evm(
        spec,
        config,
        block,
        op_tx_registry(spec),
        db,
        OpEvm2Precompiles::new(spec),
    )
}

fn make_rpc_like_revm(
    op_spec: OpSpecId,
    block: RevmBlockEnv,
    db: RevmMemoryDB,
    balance_check: bool,
    fee_charge: bool,
) -> op_revm::OpEvm<op_revm::OpContext<RevmMemoryDB>, ()> {
    let mut cfg = RevmCfgEnv::new_with_spec(op_spec);
    cfg.chain_id = 10;
    cfg.disable_balance_check = !balance_check;
    cfg.disable_fee_charge = !fee_charge;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    RevmContext::op()
        .with_block(block)
        .with_cfg(cfg)
        .with_db(db)
        .build_op()
        .with_precompiles(OpPrecompiles::new_with_spec(op_spec))
}

#[test]
fn op_spec_mapping_matches_op_revm_into_eth_spec() {
    let cases = [
        (OpSpecId::BEDROCK, RevmSpecId::MERGE, SpecId::MERGE),
        (OpSpecId::REGOLITH, RevmSpecId::MERGE, SpecId::MERGE),
        (OpSpecId::CANYON, RevmSpecId::SHANGHAI, SpecId::SHANGHAI),
        (OpSpecId::ECOTONE, RevmSpecId::CANCUN, SpecId::CANCUN),
        (OpSpecId::FJORD, RevmSpecId::CANCUN, SpecId::CANCUN),
        (OpSpecId::GRANITE, RevmSpecId::CANCUN, SpecId::CANCUN),
        (OpSpecId::HOLOCENE, RevmSpecId::CANCUN, SpecId::CANCUN),
        (OpSpecId::ISTHMUS, RevmSpecId::PRAGUE, SpecId::PRAGUE),
        (OpSpecId::JOVIAN, RevmSpecId::PRAGUE, SpecId::PRAGUE),
        (OpSpecId::KARST, RevmSpecId::OSAKA, SpecId::OSAKA),
        (OpSpecId::LAGOON, RevmSpecId::OSAKA, SpecId::OSAKA),
    ];
    for (op_spec, revm_eth, evm2_eth) in cases {
        assert_eq!(op_spec.into_eth_spec(), revm_eth, "{op_spec:?}");
        assert_eq!(
            SpecId::from(OpEvm2Spec::Op(op_spec)),
            evm2_eth,
            "{op_spec:?}"
        );
    }
}

/// Regression test for Codex P0 #1: zero-balance caller executing an EIP-1559 call with
/// `max_fee_per_gas > effective_gas_price` must observe `BALANCE(CALLER) == 0` during
/// execution and exact `op-revm` post-commit caller & vault balances (no `800,000` top-up leak).
#[test]
fn zero_balance_eip1559_caller_balance_and_empty_envelope_operator_refund_match_op_revm() {
    // Contract returning `BALANCE(CALLER)`: CALLER; BALANCE; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN
    let code = Bytes::from_static(&[0x33, 0x31, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);

    for (operator_scalar_slot8, expected_mid_balance) in [
        (U256::ZERO, U256::ZERO),
        // Jovian operator_fee_scalar = 1 at offset 20..24 (`1 << 64`), constant = 0:
        // empty envelope charges 0 upfront, but refunds `(100_000 - gas_used) * 1 * 100`!
        (U256::ONE << 64, U256::ZERO),
    ] {
        let mut evm2_db = Evm2MemoryDB::default();
        let evm2_code = Evm2Bytecode::new_raw(code.clone());
        evm2_db.insert_account_info(
            &TARGET,
            Evm2AccountInfo {
                nonce: 1,
                code_hash: evm2_code.hash_slow(),
                code: Some(evm2_code),
                ..Default::default()
            },
        );
        evm2_db.insert_account_storage(
            &L1_BLOCK_CONTRACT,
            &OPERATOR_FEE_SCALARS_SLOT,
            &operator_scalar_slot8,
        );

        let mut revm_db = RevmMemoryDB::default();
        revm_db.insert_account_info(
            TARGET,
            RevmAccountInfo::default()
                .with_nonce(1)
                .with_code(RevmBytecode::new_raw(code.clone())),
        );
        revm_db
            .insert_account_storage(
                L1_BLOCK_CONTRACT,
                OPERATOR_FEE_SCALARS_SLOT,
                operator_scalar_slot8,
            )
            .unwrap();

        let block_e2 = BlockEnvExt {
            number: U256::from(145_000_000u64),
            beneficiary: COINBASE,
            basefee: U256::ONE,
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        };
        let block_rv = RevmBlockEnv {
            number: U256::from(145_000_000u64),
            beneficiary: COINBASE,
            basefee: 1,
            gas_limit: 30_000_000,
            ..Default::default()
        };

        let mut evm2 = make_rpc_like_evm2(OpSpecId::JOVIAN, block_e2, evm2_db, false, true);
        let mut revm = make_rpc_like_revm(OpSpecId::JOVIAN, block_rv, revm_db, false, true);

        let tx_e2 = Recovered::new_unchecked(
            OpTxEnvelope::from_ethereum(TxEnvelope::Eip1559(TxEip1559 {
                chain_id: 10,
                nonce: 0,
                gas_limit: 100_000,
                max_fee_per_gas: 10,
                max_priority_fee_per_gas: 1,
                to: TxKind::Call(TARGET),
                value: U256::ZERO,
                ..Default::default()
            })),
            CALLER,
        );
        let tx_rv = OpTransaction {
            base: TxEnv {
                tx_type: 2,
                caller: CALLER,
                gas_limit: 100_000,
                gas_price: 10,
                gas_priority_fee: Some(1),
                kind: TxKind::Call(TARGET),
                value: U256::ZERO,
                nonce: 0,
                chain_id: Some(10),
                ..Default::default()
            },
            enveloped_tx: Some(Bytes::new()),
            deposit: Default::default(),
        };

        let res_e2 = evm2.transact(&tx_e2).unwrap().commit();
        let res_rv = revm.transact_commit(tx_rv).unwrap();

        assert!(res_e2.is_success() && res_rv.is_success());
        assert_eq!(res_e2.tx_gas_used(), res_rv.tx_gas_used());
        assert_eq!(
            U256::from_be_slice(&res_e2.output),
            expected_mid_balance,
            "BALANCE(CALLER) must be 0 during execution"
        );
        assert_eq!(res_e2.output.as_ref(), res_rv.output().unwrap().as_ref());

        for addr in [
            CALLER,
            COINBASE,
            L1_FEE_RECIPIENT,
            BASE_FEE_RECIPIENT,
            OPERATOR_FEE_RECIPIENT,
        ] {
            let bal_e2 = evm2
                .read_account_info(&addr)
                .unwrap()
                .map(|a| a.balance)
                .unwrap_or_default();
            let bal_rv = revm
                .0
                .ctx
                .journaled_state
                .database
                .cache
                .accounts
                .get(&addr)
                .map(|a| a.info.balance)
                .unwrap_or_default();
            assert_eq!(bal_e2, bal_rv, "post-commit balance mismatch on {addr}");
        }
    }
}

/// Verifies non-empty `enveloped_tx` L1 data fee + Isthmus/Jovian operator fee charges,
/// refunds, vault payouts, and cold EIP-2929 journal status of `L1_BLOCK_CONTRACT`.
#[test]
fn nonempty_envelope_l1_and_operator_fees_and_cold_l1block_journal_match_op_revm() {
    // Contract measuring `BALANCE(L1_BLOCK_CONTRACT)` twice to prove 1st touch is cold (2600) and 2nd is warm (100):
    // GAS; PUSH20 L1_BLOCK_CONTRACT; BALANCE; POP; GAS; SWAP1; SUB; PUSH1 0; MSTORE;
    // GAS; PUSH20 L1_BLOCK_CONTRACT; BALANCE; POP; GAS; SWAP1; SUB; PUSH1 32; MSTORE;
    // PUSH1 64; PUSH1 0; RETURN
    let mut probe = Vec::new();
    for slot_off in [0x00u8, 0x20u8] {
        probe.push(0x5a); // GAS
        probe.push(0x73); // PUSH20
        probe.extend_from_slice(L1_BLOCK_CONTRACT.as_slice());
        probe.extend_from_slice(&[0x31, 0x50, 0x5a, 0x90, 0x03, 0x60, slot_off, 0x52]);
    }
    probe.extend_from_slice(&[0x60, 0x40, 0x60, 0x00, 0xf3]);
    let code = Bytes::from(probe);

    let mut scalars = [0u8; 32];
    scalars[16..20].copy_from_slice(&1368u32.to_be_bytes()); // base_fee_scalar
    scalars[20..24].copy_from_slice(&810949u32.to_be_bytes()); // blob_base_fee_scalar
    let scalars_word = U256::from_be_bytes(scalars);

    let mut op_scalars = [0u8; 32];
    op_scalars[20..24].copy_from_slice(&2500u32.to_be_bytes()); // operator_fee_scalar
    op_scalars[24..32].copy_from_slice(&500u64.to_be_bytes()); // operator_fee_constant
    let op_scalars_word = U256::from_be_bytes(op_scalars);

    let caller_init_balance = U256::from(10_000_000_000_000_000u128);
    let enveloped = Bytes::from(vec![0x02; 180]);

    for op_spec in [
        OpSpecId::ECOTONE,
        OpSpecId::FJORD,
        OpSpecId::ISTHMUS,
        OpSpecId::JOVIAN,
    ] {
        let mut evm2_db = Evm2MemoryDB::default();
        evm2_db.insert_account_info(
            &CALLER,
            Evm2AccountInfo {
                balance: caller_init_balance,
                ..Default::default()
            },
        );
        let evm2_code = Evm2Bytecode::new_raw(code.clone());
        evm2_db.insert_account_info(
            &TARGET,
            Evm2AccountInfo {
                nonce: 1,
                code_hash: evm2_code.hash_slow(),
                code: Some(evm2_code),
                ..Default::default()
            },
        );
        evm2_db.insert_account_storage(
            &L1_BLOCK_CONTRACT,
            &L1_BASE_FEE_SLOT,
            &U256::from(1_000_000_000u64),
        );
        evm2_db.insert_account_storage(
            &L1_BLOCK_CONTRACT,
            &ECOTONE_L1_BLOB_BASE_FEE_SLOT,
            &U256::from(2_000_000u64),
        );
        evm2_db.insert_account_storage(
            &L1_BLOCK_CONTRACT,
            &ECOTONE_L1_FEE_SCALARS_SLOT,
            &scalars_word,
        );
        evm2_db.insert_account_storage(
            &L1_BLOCK_CONTRACT,
            &OPERATOR_FEE_SCALARS_SLOT,
            &op_scalars_word,
        );

        let mut revm_db = RevmMemoryDB::default();
        revm_db.insert_account_info(
            CALLER,
            RevmAccountInfo {
                balance: caller_init_balance,
                ..Default::default()
            },
        );
        revm_db.insert_account_info(
            TARGET,
            RevmAccountInfo::default()
                .with_nonce(1)
                .with_code(RevmBytecode::new_raw(code.clone())),
        );
        for (slot, val) in [
            (L1_BASE_FEE_SLOT, U256::from(1_000_000_000u64)),
            (ECOTONE_L1_BLOB_BASE_FEE_SLOT, U256::from(2_000_000u64)),
            (ECOTONE_L1_FEE_SCALARS_SLOT, scalars_word),
            (OPERATOR_FEE_SCALARS_SLOT, op_scalars_word),
        ] {
            revm_db
                .insert_account_storage(L1_BLOCK_CONTRACT, slot, val)
                .unwrap();
        }

        let mut evm2 = make_rpc_like_evm2(
            op_spec,
            BlockEnvExt {
                number: U256::from(150_000_000u64),
                beneficiary: COINBASE,
                basefee: U256::from(7u64),
                gas_limit: U256::from(30_000_000u64),
                ..Default::default()
            },
            evm2_db,
            true,
            true,
        );
        let mut revm = make_rpc_like_revm(
            op_spec,
            RevmBlockEnv {
                number: U256::from(150_000_000u64),
                beneficiary: COINBASE,
                basefee: 7,
                gas_limit: 30_000_000,
                ..Default::default()
            },
            revm_db,
            true,
            true,
        );

        let tx_e2 = Recovered::new_unchecked(
            OpTxEnvelope::from_ethereum_with_enveloped(
                TxEnvelope::Eip1559(TxEip1559 {
                    chain_id: 10,
                    nonce: 0,
                    gas_limit: 120_000,
                    max_fee_per_gas: 25,
                    max_priority_fee_per_gas: 3,
                    to: TxKind::Call(TARGET),
                    value: U256::from(1_234u64),
                    ..Default::default()
                }),
                Some(enveloped.clone()),
            ),
            CALLER,
        );
        let tx_rv = OpTransaction {
            base: TxEnv {
                tx_type: 2,
                caller: CALLER,
                gas_limit: 120_000,
                gas_price: 25,
                gas_priority_fee: Some(3),
                kind: TxKind::Call(TARGET),
                value: U256::from(1_234u64),
                nonce: 0,
                chain_id: Some(10),
                ..Default::default()
            },
            enveloped_tx: Some(enveloped.clone()),
            deposit: Default::default(),
        };

        let res_e2 = evm2.transact(&tx_e2).unwrap().commit();
        let res_rv = revm.transact_commit(tx_rv).unwrap();

        assert_eq!(res_e2.tx_gas_used(), res_rv.tx_gas_used(), "{op_spec:?}");
        assert_eq!(
            res_e2.output.as_ref(),
            res_rv.output().unwrap().as_ref(),
            "L1_BLOCK_CONTRACT cold/warm gas must match op-revm on {op_spec:?}"
        );
        let first_cost = U256::from_be_slice(&res_e2.output[..32]);
        let second_cost = U256::from_be_slice(&res_e2.output[32..64]);
        assert!(
            first_cost > second_cost + U256::from(2400u64),
            "first touch of L1_BLOCK_CONTRACT must remain cold ({first_cost} vs {second_cost})"
        );

        for addr in [
            CALLER,
            TARGET,
            COINBASE,
            L1_FEE_RECIPIENT,
            BASE_FEE_RECIPIENT,
            OPERATOR_FEE_RECIPIENT,
        ] {
            let bal_e2 = evm2
                .read_account_info(&addr)
                .unwrap()
                .map(|a| a.balance)
                .unwrap_or_default();
            let bal_rv = revm
                .0
                .ctx
                .journaled_state
                .database
                .cache
                .accounts
                .get(&addr)
                .map(|a| a.info.balance)
                .unwrap_or_default();
            assert_eq!(bal_e2, bal_rv, "{op_spec:?} balance mismatch on {addr}");
        }
    }
}

/// Verifies that a committed transaction modifying `L1_BLOCK_CONTRACT` slot 8 is immediately
/// observed by the next committed transaction on the same reused `Evm` (`P1 #4`).
#[test]
fn mid_simulation_l1_block_slot8_mutation_updates_next_committed_tx_operator_refund() {
    // Contract at L1_BLOCK_CONTRACT that writes `1 << 64` (operator_fee_scalar = 1) into slot 8:
    // PUSH9 0x010000000000000000; PUSH1 8; SSTORE; STOP
    let mut writer = vec![0x68, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0x60, 0x08, 0x55, 0x00];
    let writer_code = Evm2Bytecode::new_raw(Bytes::from(std::mem::take(&mut writer)));

    let mut db = Evm2MemoryDB::default();
    db.insert_account_info(
        &L1_BLOCK_CONTRACT,
        Evm2AccountInfo {
            nonce: 1,
            code_hash: writer_code.hash_slow(),
            code: Some(writer_code),
            ..Default::default()
        },
    );

    let mut evm = make_rpc_like_evm2(
        OpSpecId::JOVIAN,
        BlockEnvExt {
            number: U256::from(145_000_000u64),
            basefee: U256::ZERO,
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        },
        db,
        false,
        true,
    );

    // Warm the read-only cache first (scalar = 0), then run a committed tx updating slot 8!
    let ro_probe = Recovered::new_unchecked(
        OpTxEnvelope::from_ethereum(TxEnvelope::Legacy(TxLegacy {
            chain_id: Some(10),
            nonce: 0,
            gas_price: 0,
            gas_limit: 50_000,
            to: TxKind::Call(TARGET),
            value: U256::ZERO,
            input: Bytes::new(),
        }))
        .with_read_only(true),
        CALLER,
    );
    assert!(evm.call_tx(&ro_probe).unwrap().is_success());
    assert!(evm.ext().read_only_l1_block_info.is_some());

    // Tx 1 (committed): writes slot 8 = `1 << 64` on L1_BLOCK_CONTRACT.
    let tx1 = Recovered::new_unchecked(
        OpTxEnvelope::from_ethereum(TxEnvelope::Legacy(TxLegacy {
            chain_id: Some(10),
            nonce: 0,
            gas_price: 0,
            gas_limit: 100_000,
            to: TxKind::Call(L1_BLOCK_CONTRACT),
            value: U256::ZERO,
            input: Bytes::new(),
        })),
        CALLER,
    );
    assert!(evm.transact(&tx1).unwrap().commit().is_success());
    assert_eq!(
        evm.read_account_info(&CALLER).unwrap().unwrap().balance,
        U256::ZERO
    );

    // Tx 2 (committed): empty call with gas_limit 100_000 (uses 21_000) must observe new slot 8
    // and receive `(100_000 - 21_000) * 1 * 100 = 7,900,000` operator refund!
    let tx2 = Recovered::new_unchecked(
        OpTxEnvelope::from_ethereum(TxEnvelope::Legacy(TxLegacy {
            chain_id: Some(10),
            nonce: 1,
            gas_price: 0,
            gas_limit: 100_000,
            to: TxKind::Call(TARGET),
            value: U256::ZERO,
            input: Bytes::new(),
        })),
        CALLER,
    );
    let res2 = evm.transact(&tx2).unwrap().commit();
    assert!(res2.is_success());
    assert_eq!(res2.tx_gas_used(), 21_000);
    assert_eq!(
        evm.read_account_info(&CALLER).unwrap().unwrap().balance,
        U256::from(7_900_000u64)
    );
}

/// Differential test for all 12 `0x7E` Deposit matrix cases across `BEDROCK`, `REGOLITH`,
/// and `KARST` (Codex P0 #2: mint/value single deduction, REVERT vs halt rollback, system tx,
/// intrinsic failure, top-level CREATE affordability-before-nonce-bump, and EIP-7825 exemption).
#[test]
fn deposit_matrix_matches_op_revm_across_bedrock_regolith_and_karst() {
    // Targets:
    // - OK_TARGET: SSTORE(0, 0) clearing slot 0 (which starts as 1) to test refund behavior
    // - REVERT_TARGET: PUSH1 0; PUSH1 0; REVERT
    // - HALT_TARGET: 0xfe (INVALID)
    let ok_addr = address!("4000000000000000000000000000000000000001");
    let rev_addr = address!("4000000000000000000000000000000000000002");
    let halt_addr = address!("4000000000000000000000000000000000000003");

    let ok_code = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0x55, 0x00]);
    let rev_code = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]);
    let halt_code = Bytes::from_static(&[0xfe]);

    #[derive(Clone)]
    struct Case {
        name: &'static str,
        is_system: bool,
        to: TxKind,
        mint: Option<u128>,
        value: U256,
        gas_limit: u64,
        input: Bytes,
        balance_check: bool,
    }

    let cases = [
        Case {
            name: "ordinary_success_with_mint_and_value_and_refund",
            is_system: false,
            to: TxKind::Call(ok_addr),
            mint: Some(10),
            value: U256::from(4),
            gas_limit: 100_000,
            input: Bytes::new(),
            balance_check: true,
        },
        Case {
            name: "ordinary_revert_keeps_mint_and_value_floor",
            is_system: false,
            to: TxKind::Call(rev_addr),
            mint: Some(10),
            value: U256::from(45),
            gas_limit: 100_000,
            input: Bytes::new(),
            balance_check: false,
        },
        Case {
            name: "ordinary_halt_rolls_back_to_mint_on_regolith",
            is_system: false,
            to: TxKind::Call(halt_addr),
            mint: Some(10),
            value: U256::from(45),
            gas_limit: 100_000,
            input: Bytes::new(),
            balance_check: false,
        },
        Case {
            name: "ordinary_intrinsic_too_low",
            is_system: false,
            to: TxKind::Call(ok_addr),
            mint: Some(10),
            value: U256::ZERO,
            gas_limit: 20_000,
            input: Bytes::new(),
            balance_check: true,
        },
        Case {
            name: "system_success",
            is_system: true,
            to: TxKind::Call(ok_addr),
            mint: Some(10),
            value: U256::from(4),
            gas_limit: 100_000,
            input: Bytes::new(),
            balance_check: true,
        },
        Case {
            name: "system_revert",
            is_system: true,
            to: TxKind::Call(rev_addr),
            mint: Some(10),
            value: U256::ZERO,
            gas_limit: 100_000,
            input: Bytes::new(),
            balance_check: true,
        },
        Case {
            name: "system_halt",
            is_system: true,
            to: TxKind::Call(halt_addr),
            mint: Some(10),
            value: U256::ZERO,
            gas_limit: 100_000,
            input: Bytes::new(),
            balance_check: true,
        },
        Case {
            name: "system_intrinsic_too_low",
            is_system: true,
            to: TxKind::Call(ok_addr),
            mint: Some(10),
            value: U256::ZERO,
            gas_limit: 20_000,
            input: Bytes::new(),
            balance_check: true,
        },
        Case {
            name: "create_insufficient_funds_check_nonce_before_bump",
            is_system: false,
            to: TxKind::Create,
            mint: Some(10),
            value: U256::from(50),
            gas_limit: 100_000,
            input: Bytes::from_static(&[0x00]),
            balance_check: true,
        },
        Case {
            name: "deposit_exempt_from_eip7825_and_eip3860_top_level_size",
            is_system: false,
            to: TxKind::Create,
            mint: Some(100),
            value: U256::ZERO,
            gas_limit: 25_000_000,
            input: Bytes::from(vec![0u8; 49_153]),
            balance_check: true,
        },
    ];

    for op_spec in [OpSpecId::BEDROCK, OpSpecId::REGOLITH, OpSpecId::KARST] {
        for case in &cases {
            let mut evm2_db = Evm2MemoryDB::default();
            evm2_db.insert_account_info(
                &CALLER,
                Evm2AccountInfo {
                    nonce: 7,
                    balance: U256::ZERO,
                    ..Default::default()
                },
            );
            for (addr, c) in [
                (ok_addr, &ok_code),
                (rev_addr, &rev_code),
                (halt_addr, &halt_code),
            ] {
                let bc = Evm2Bytecode::new_raw(c.clone());
                evm2_db.insert_account_info(
                    &addr,
                    Evm2AccountInfo {
                        nonce: 1,
                        code_hash: bc.hash_slow(),
                        code: Some(bc),
                        ..Default::default()
                    },
                );
            }
            evm2_db.insert_account_storage(&ok_addr, &U256::ZERO, &U256::ONE);

            let mut revm_db = RevmMemoryDB::default();
            revm_db.insert_account_info(
                CALLER,
                RevmAccountInfo {
                    nonce: 7,
                    balance: U256::ZERO,
                    ..Default::default()
                },
            );
            for (addr, c) in [
                (ok_addr, &ok_code),
                (rev_addr, &rev_code),
                (halt_addr, &halt_code),
            ] {
                revm_db.insert_account_info(
                    addr,
                    RevmAccountInfo::default()
                        .with_nonce(1)
                        .with_code(RevmBytecode::new_raw(c.clone())),
                );
            }
            revm_db
                .insert_account_storage(ok_addr, U256::ZERO, U256::ONE)
                .unwrap();

            let mut evm2 = make_rpc_like_evm2(
                op_spec,
                BlockEnvExt {
                    gas_limit: U256::from(60_000_000u64),
                    ..Default::default()
                },
                evm2_db,
                case.balance_check,
                true,
            );
            let mut revm = make_rpc_like_revm(
                op_spec,
                RevmBlockEnv {
                    gas_limit: 60_000_000,
                    ..Default::default()
                },
                revm_db,
                case.balance_check,
                true,
            );

            let tx_e2 = Recovered::new_unchecked(
                OpTxEnvelope::from_deposit(OpDepositTx {
                    source_hash: B256::repeat_byte(0xaa),
                    mint: case.mint,
                    is_system_transaction: case.is_system,
                    to: case.to,
                    value: case.value,
                    gas_limit: case.gas_limit,
                    gas_price: 0,
                    input: case.input.clone(),
                }),
                CALLER,
            );
            let tx_rv = OpTransaction {
                base: TxEnv {
                    tx_type: DEPOSIT_TRANSACTION_TYPE,
                    caller: CALLER,
                    gas_limit: case.gas_limit,
                    gas_price: 0,
                    kind: case.to,
                    value: case.value,
                    data: case.input.clone(),
                    ..Default::default()
                },
                enveloped_tx: None,
                deposit: DepositTransactionParts {
                    source_hash: B256::repeat_byte(0xaa),
                    mint: case.mint,
                    is_system_transaction: case.is_system,
                },
            };

            let res_e2 = evm2.transact(&tx_e2).unwrap().commit();
            let res_rv = revm.transact_commit(tx_rv).unwrap();

            let label = format!("{op_spec:?} / {}", case.name);
            assert_eq!(
                serde_json::to_value(DebankSingleCallResult::from(res_e2.clone())).unwrap(),
                serde_json::to_value(DebankSingleCallResult::from(res_rv.clone())).unwrap(),
                "DebankSingleCallResult mismatch on {label}"
            );
            assert_eq!(
                serde_json::to_value(PreResult::from(res_e2.clone())).unwrap(),
                serde_json::to_value(PreResult::from(res_rv.clone())).unwrap(),
                "PreResult mismatch on {label}"
            );
            if res_e2.ext.failed_deposit {
                assert!(
                    !res_e2.stop.is_out_of_gas(),
                    "FailedDeposit stop must not be OOG"
                );
            }

            let caller_e2 = evm2.read_account_info(&CALLER).unwrap().unwrap();
            let caller_rv = &revm
                .0
                .ctx
                .journaled_state
                .database
                .cache
                .accounts
                .get(&CALLER)
                .unwrap()
                .info;
            assert_eq!(
                (caller_e2.balance, caller_e2.nonce),
                (caller_rv.balance, caller_rv.nonce),
                "caller post-commit (balance, nonce) mismatch on {label}"
            );
        }
    }
}

/// Regression test for Codex P1 #6: top-level `PrecompileErrorWithContext(...)` formatting,
/// OP BN254/BLS12-381 input-size caps, and `MODEXP` header size-vs-gas validation order
/// on both Jovian (`u256::MAX` base_len) and Karst (`1025` base_len at 24,000 gas).
#[test]
fn precompile_error_contexts_and_modexp_validation_order_match_op_revm() {
    let cases: &[(OpSpecId, alloy::primitives::Address, Vec<u8>, u64)] = &[
        // BN254_PAIR invalid length (1 byte) at 100k gas -> contextual error, at 30k gas -> OOG
        (
            OpSpecId::JOVIAN,
            address!("0000000000000000000000000000000000000008"),
            vec![0x11],
            100_000,
        ),
        (
            OpSpecId::JOVIAN,
            address!("0000000000000000000000000000000000000008"),
            vec![0x11],
            30_000,
        ),
        // Karst BN254_PAIR cap = 57,600: 57,600 -> OOG at 1M gas; 57,601 -> contextual length error
        (
            OpSpecId::KARST,
            address!("0000000000000000000000000000000000000008"),
            vec![0u8; 57_600],
            1_000_000,
        ),
        (
            OpSpecId::KARST,
            address!("0000000000000000000000000000000000000008"),
            vec![0u8; 57_601],
            1_000_000,
        ),
        // Jovian BLS G1 MSM cap = 288,960: 288,961 -> verbatim Jovian error
        (
            OpSpecId::JOVIAN,
            address!("000000000000000000000000000000000000000c"),
            vec![0u8; 288_961],
            6_000_000,
        ),
        // Isthmus BLS G2 MSM cap = 488,448: 488,449 -> verbatim Isthmus error (without suffix)
        (
            OpSpecId::ISTHMUS,
            address!("000000000000000000000000000000000000000e"),
            vec![0u8; 488_449],
            6_000_000,
        ),
        // Karst MODEXP with base_len = 1025 at 24,000 gas -> ModexpEip7823LimitSize (NOT OOG!)
        (
            OpSpecId::KARST,
            address!("0000000000000000000000000000000000000005"),
            U256::from(1025u64).to_be_bytes::<32>().to_vec(),
            24_000,
        ),
        // Jovian MODEXP with base_len = U256::MAX at 50,000 gas -> ModexpEip7823LimitSize (NOT OOG!)
        (
            OpSpecId::JOVIAN,
            address!("0000000000000000000000000000000000000005"),
            vec![0xff; 32],
            50_000,
        ),
        // P256VERIFY gas: 3,450 on Jovian vs 6,900 on Karst
        (
            OpSpecId::JOVIAN,
            address!("0000000000000000000000000000000000000100"),
            Vec::new(),
            100_000,
        ),
        (
            OpSpecId::KARST,
            address!("0000000000000000000000000000000000000100"),
            Vec::new(),
            100_000,
        ),
    ];

    for (idx, (op_spec, to, input, gas_limit)) in cases.iter().enumerate() {
        let mut evm2 = make_rpc_like_evm2(
            *op_spec,
            BlockEnvExt {
                gas_limit: U256::from(30_000_000u64),
                ..Default::default()
            },
            Evm2MemoryDB::default(),
            false,
            false,
        );
        let mut revm = make_rpc_like_revm(
            *op_spec,
            RevmBlockEnv {
                gas_limit: 30_000_000,
                ..Default::default()
            },
            RevmMemoryDB::default(),
            false,
            false,
        );

        let tx_e2 = Recovered::new_unchecked(
            OpTxEnvelope::from_ethereum(TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(10),
                nonce: 0,
                gas_price: 0,
                gas_limit: *gas_limit,
                to: TxKind::Call(*to),
                value: U256::ZERO,
                input: Bytes::from(input.clone()),
            }))
            .with_read_only(true),
            CALLER,
        );
        let tx_rv = OpTransaction {
            base: TxEnv {
                caller: CALLER,
                gas_limit: *gas_limit,
                kind: TxKind::Call(*to),
                data: Bytes::from(input.clone()),
                chain_id: Some(10),
                ..Default::default()
            },
            enveloped_tx: Some(Bytes::new()),
            deposit: Default::default(),
        };

        let res_e2 = evm2.call_tx(&tx_e2).unwrap();
        let res_rv = revm.transact(tx_rv).unwrap().result;

        assert_eq!(
            serde_json::to_value(DebankSingleCallResult::from(res_e2.clone())).unwrap(),
            serde_json::to_value(DebankSingleCallResult::from(res_rv.clone())).unwrap(),
            "case {idx} ({op_spec:?} -> {to})"
        );
        if res_e2.is_halt() {
            assert_eq!(
                OpTxResultExt::halt_text(&res_e2),
                match &res_rv {
                    revm::context::result::ExecutionResult::Halt { reason, .. } => {
                        format!("{reason:?}")
                    }
                    other => panic!("expected revm halt, got {other:?}"),
                },
                "case {idx} halt_text"
            );
        }
    }
}

/// Verifies pre-Bedrock Istanbul `CREATE` / `CREATE2` whitelist inside a call and top-level
/// deployment whitelist rejection on `OpEvm2Spec::LegacyIstanbul`.
#[test]
fn legacy_istanbul_whitelist_covers_top_level_and_nested_create_and_create2() {
    let factory = address!("2222222222222222222222222222222222222222");
    let spec = OpEvm2Spec::LegacyIstanbul;

    for (owner, listed, created) in [
        (U256::ZERO, false, true),
        (U256::from(0xabcu64), false, false),
        (U256::from(0xabcu64), true, true),
    ] {
        for create2 in [false, true] {
            let mut code = [0x60, 0x00].repeat(if create2 { 4 } else { 3 });
            code.push(if create2 { 0xf5 } else { 0xf0 });
            code.extend([
                0x60, 0, 0x52, 0x3d, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0, 0xf3,
            ]);
            let bc = Evm2Bytecode::new_raw(Bytes::from(code));

            let mut db = Evm2MemoryDB::default();
            db.insert_account_info(
                &factory,
                Evm2AccountInfo {
                    nonce: 1,
                    code_hash: bc.hash_slow(),
                    code: Some(bc),
                    ..Default::default()
                },
            );
            db.insert_account_info(
                &OVM_DEPLOYER_WHITELIST,
                Evm2AccountInfo {
                    nonce: 1,
                    ..Default::default()
                },
            );
            db.insert_account_storage(&OVM_DEPLOYER_WHITELIST, &U256::ZERO, &owner);
            db.insert_account_storage(
                &OVM_DEPLOYER_WHITELIST,
                &whitelist_key(factory),
                &U256::from(u8::from(listed)),
            );

            let mut version = Version::new(SpecId::from(spec));
            version.chain_id = 10;
            version.features.remove(
                EvmFeatures::BALANCE_CHECK
                    | EvmFeatures::FEE_CHARGE
                    | EvmFeatures::EIP3607
                    | EvmFeatures::BLOCK_GAS_LIMIT_CHECK
                    | EvmFeatures::BASE_FEE_CHECK,
            );
            let mut evm = new_op_evm(
                spec,
                op_execution_config(spec, version),
                BlockEnvExt {
                    gas_limit: U256::from(15_000_000u64),
                    ..Default::default()
                },
                op_tx_registry(spec),
                db,
                OpEvm2Precompiles::new(spec),
            );

            let tx = Recovered::new_unchecked(
                OpTxEnvelope::from_ethereum(TxEnvelope::Legacy(TxLegacy {
                    chain_id: Some(10),
                    nonce: 0,
                    gas_price: 0,
                    gas_limit: 1_000_000,
                    to: TxKind::Call(factory),
                    value: U256::ZERO,
                    input: Bytes::new(),
                }))
                .with_read_only(true),
                CALLER,
            );
            let res = evm.call_tx(&tx).unwrap();
            assert!(res.is_success());
            assert_eq!(
                !U256::from_be_slice(&res.output[..32]).is_zero(),
                created,
                "owner={owner}, listed={listed}, create2={create2}"
            );
            let expected_ret_len = if created {
                0
            } else {
                not_whitelisted_output(factory).len()
            };
            assert_eq!(
                U256::from_be_slice(&res.output[32..]),
                U256::from(expected_ret_len)
            );
        }
    }
}

mod codex_review_regressions {
    use super::*;
    use alloy::primitives::Address;

    fn both_dbs(
        accounts: &[(Address, u64, U256, &[u8])],
        slots: &[(Address, U256, U256)],
    ) -> (Evm2MemoryDB, RevmMemoryDB) {
        let mut a = Evm2MemoryDB::default();
        let mut b = RevmMemoryDB::default();
        for &(addr, n, v, code) in accounts {
            let bc = Evm2Bytecode::new_raw(Bytes::copy_from_slice(code));
            a.insert_account_info(
                &addr,
                Evm2AccountInfo {
                    nonce: n,
                    balance: v,
                    code_hash: bc.hash_slow(),
                    code: Some(bc),
                    ..Default::default()
                },
            );
            b.insert_account_info(
                addr,
                RevmAccountInfo {
                    nonce: n,
                    balance: v,
                    ..Default::default()
                }
                .with_code(RevmBytecode::new_raw(Bytes::copy_from_slice(code))),
            );
        }
        for &(addr, k, v) in slots {
            a.insert_account_storage(&addr, &k, &v);
            b.insert_account_storage(addr, k, v).unwrap();
        }
        (a, b)
    }

    fn make_both(
        s: OpSpecId,
        db: (Evm2MemoryDB, RevmMemoryDB),
        balance: bool,
        charge: bool,
    ) -> (
        evm2::Evm<'static, OpEvmTypes>,
        op_revm::OpEvm<op_revm::OpContext<RevmMemoryDB>, ()>,
    ) {
        (
            make_rpc_like_evm2(
                s,
                BlockEnvExt {
                    number: U256::from(123),
                    basefee: U256::from(7),
                    beneficiary: COINBASE,
                    gas_limit: U256::from(50_000_000),
                    ..Default::default()
                },
                db.0,
                balance,
                charge,
            ),
            make_rpc_like_revm(
                s,
                RevmBlockEnv {
                    number: U256::from(123),
                    basefee: 7,
                    beneficiary: COINBASE,
                    gas_limit: 50_000_000,
                    ..Default::default()
                },
                db.1,
                balance,
                charge,
            ),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn deb(
        caller: Address,
        to: TxKind,
        gas: u64,
        mint: u128,
        value: U256,
        data: Bytes,
        price: u128,
        sys: bool,
    ) -> (Recovered<OpTxEnvelope>, OpTransaction<TxEnv>) {
        let h = B256::repeat_byte(0xfa);
        (
            Recovered::new_unchecked(
                OpTxEnvelope::from_deposit(OpDepositTx {
                    source_hash: h,
                    mint: Some(mint),
                    is_system_transaction: sys,
                    to,
                    value,
                    gas_limit: gas,
                    gas_price: price,
                    input: data.clone(),
                }),
                caller,
            ),
            OpTransaction {
                base: TxEnv {
                    tx_type: DEPOSIT_TRANSACTION_TYPE,
                    caller,
                    gas_limit: gas,
                    kind: to,
                    gas_price: price,
                    value,
                    data,
                    ..Default::default()
                },
                enveloped_tx: None,
                deposit: DepositTransactionParts {
                    source_hash: h,
                    mint: Some(mint),
                    is_system_transaction: sys,
                },
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn normal(
        caller: Address,
        nonce: u64,
        to: TxKind,
        gas: u64,
        price: u128,
        value: U256,
        input: Bytes,
        enveloped_tx: Option<Bytes>,
    ) -> (Recovered<OpTxEnvelope>, OpTransaction<TxEnv>) {
        (
            Recovered::new_unchecked(
                OpTxEnvelope::from_ethereum_with_enveloped(
                    TxEnvelope::Legacy(TxLegacy {
                        chain_id: Some(10),
                        nonce,
                        gas_price: price,
                        gas_limit: gas,
                        to,
                        value,
                        input: input.clone(),
                    }),
                    enveloped_tx.clone(),
                ),
                caller,
            ),
            OpTransaction {
                base: TxEnv {
                    tx_type: 0,
                    caller,
                    gas_limit: gas,
                    kind: to,
                    gas_price: price,
                    nonce,
                    chain_id: Some(10),
                    value,
                    data: input,
                    ..Default::default()
                },
                enveloped_tx,
                deposit: Default::default(),
            },
        )
    }

    #[test]
    fn deposit_create_at_max_nonce() {
        let init = alloy::hex::decode("602a60005360016000f3").unwrap();
        let db = both_dbs(&[(CALLER, u64::MAX, U256::ZERO, &[])], &[]);
        let (mut a, mut b) = make_both(OpSpecId::KARST, db, true, true);
        let (candidate, reference) = deb(
            CALLER,
            TxKind::Create,
            100_000,
            10,
            U256::from(4),
            init.into(),
            0,
            false,
        );
        let l = a.transact(&candidate).unwrap().commit();
        let r = b.transact_commit(reference).unwrap();
        let expected = (
            r.is_success(),
            r.created_address(),
            r.tx_gas_used(),
            b.0.ctx.journaled_state.database.cache.accounts[&CALLER]
                .info
                .balance,
        );
        assert_eq!(expected, (true, None, 53_138, U256::from(10)));
        assert_eq!(
            expected,
            (
                l.is_success(),
                l.created_address,
                l.tx_gas_used(),
                a.read_account_info(&CALLER).unwrap().unwrap().balance
            )
        );
    }

    #[test]
    fn failed_deposit_mint_does_not_wrap() {
        let db = both_dbs(&[(CALLER, 7, U256::MAX, &[])], &[]);
        let (mut a, mut b) = make_both(OpSpecId::KARST, db, true, true);
        let (candidate, reference) = deb(
            CALLER,
            TxKind::Call(TARGET),
            5,
            10,
            U256::ZERO,
            Bytes::new(),
            0,
            false,
        );
        let l = a.transact(&candidate).unwrap().commit();
        let r = b.transact_commit(reference).unwrap();
        assert!(r.is_halt() && l.ext.failed_deposit);
        let expected = &b.0.ctx.journaled_state.database.cache.accounts[&CALLER].info;
        let actual = a.read_account_info(&CALLER).unwrap().unwrap();
        assert_eq!(
            (expected.balance, expected.nonce),
            (actual.balance, actual.nonce)
        );
    }

    #[test]
    fn max_fee_product_rejected_with_balance_checks() {
        let db = both_dbs(&[(CALLER, 7, U256::MAX, &[])], &[]);
        let (mut a, mut b) = make_both(OpSpecId::JOVIAN, db, true, true);
        let (candidate, reference) = normal(
            CALLER,
            7,
            TxKind::Call(TARGET),
            100_000,
            u128::MAX,
            U256::ZERO,
            Bytes::new(),
            Some(Bytes::new()),
        );
        let r = b.transact_commit(reference).unwrap_err();
        assert!(format!("{r:?}").contains("OverflowPaymentInTransaction"));
        let l = a.call_tx(&candidate).unwrap_err();
        assert!(format!("{l:?}").contains("OverflowPaymentInTransaction"));
    }

    #[test]
    fn deposit_balance_check_is_independent_of_fee_charging() {
        let db = both_dbs(&[(CALLER, 7, U256::ZERO, &[])], &[]);
        let (mut a, mut b) = make_both(OpSpecId::REGOLITH, db, true, false);
        let (candidate, reference) = deb(
            CALLER,
            TxKind::Call(TARGET),
            100_000,
            10,
            U256::from(45),
            Bytes::from_static(&[0]),
            0,
            false,
        );
        let l = a.transact(&candidate).unwrap().commit();
        let r = b.transact_commit(reference).unwrap();
        assert!(r.is_halt());
        assert_eq!(
            (r.is_success(), r.tx_gas_used()),
            (l.is_success(), l.tx_gas_used())
        );
    }

    #[test]
    fn cache_after_deposit() {
        let code = alloy::hex::decode("6801000000000000000060085500").unwrap();
        let db = both_dbs(
            &[
                (CALLER, 0, U256::from(1000), &[]),
                (L1_BLOCK_CONTRACT, 1, U256::ZERO, &code),
            ],
            &[],
        );
        let (mut a, _) = make_both(OpSpecId::JOVIAN, db, false, true);
        let mut probe = normal(
            CALLER,
            0,
            TxKind::Call(TARGET),
            100_000,
            0,
            U256::ZERO,
            Bytes::new(),
            Some(Bytes::from_static(&[0x02])),
        )
        .0;
        probe.inner_mut().set_read_only(true);
        assert!(a.call_tx(&probe).unwrap().is_success());
        let tx = deb(
            COINBASE,
            TxKind::Call(L1_BLOCK_CONTRACT),
            100_000,
            10,
            U256::ZERO,
            Bytes::new(),
            0,
            false,
        );
        assert!(a.transact(&tx.0).unwrap().commit().is_success());
        let actual = a
            .state_mut()
            .storage_slot_untracked(&L1_BLOCK_CONTRACT, &OPERATOR_FEE_SCALARS_SLOT)
            .unwrap();
        assert_eq!(actual, U256::ONE << 64);
        let stale = a.call_tx(&probe);
        a.ext_mut().read_only_l1_block_info = None;
        let fresh = a.call_tx(&probe);
        assert!(matches!(
            fresh,
            Err(evm2::registry::HandlerError::InsufficientFunds { fee, balance })
                if fee == U256::from(10_000_000) && balance == U256::from(1_000)
        ));
        assert_eq!(
            format!("{fresh:?}"),
            format!("{stale:?}"),
            "read-only fee check before and after forced reload"
        );
    }
}
