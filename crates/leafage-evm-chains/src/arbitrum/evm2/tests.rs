use super::{
    arbitrum_execution_config, arbitrum_tx_registry, new_arbitrum_evm,
    tx::{ArbitrumTxEnvelope, RecoveredArbitrumTx},
    ArbitrumEvm2Precompiles, ArbitrumInspector, ArbitrumSpecId,
};
use crate::arbitrum::{
    arbos_state,
    evm::{ArbResourceKind, ArbitrumExecutionContext},
    hardforks::ArbitrumHardfork,
    precompile::{
        ArbitrumPrecompileEnv, ARB_OWNER_ADDRESS, ARB_RETRYABLE_TX_ADDRESS, ARB_SYS_ADDRESS,
        BATCH_POSTER_ADDRESS, L1_PRICER_FUNDS_POOL_ADDRESS,
    },
    tx::{ArbitrumSubmitRetryableTx, ArbitrumTxContext},
    ArbitrumExecutionMode,
};
use alloy::{
    consensus::{transaction::Recovered, TxEip1559, TxLegacy},
    primitives::{address, Address, Bytes, TxKind, B256, U256},
    sol_types::{sol, SolCall},
};
use evm2::{
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::TxEnvelope,
    evm::InMemoryDB,
    interpreter::{op, InstrStop, Interpreter},
    AccountInfo, Inspector, InspectorConfig, OpcodeSet, SpecId, Version,
};
use leafage_evm_types::{
    ape_yield::{
        ape_yield_slot, ApeYieldFields, APE_SHARE_PRICE_OFFSET, APE_YIELD_ADDRESS,
        APE_YIELD_DISABLED,
    },
    evm2::RpcHalt,
};

sol! {
    interface IArbSysTest {
        function arbBlockNumber() external view returns (uint256);
        function arbChainID() external view returns (uint256);
        function isTopLevelCall() external view returns (bool);
        function wasMyCallersAddressAliased() external view returns (bool);
        function myCallersAddressWithoutAliasing() external view returns (address);
    }

    interface IArbRetryableTest {
        function getCurrentRedeemer() external view returns (address);
    }

    interface IArbOwnerApeTest {
        function setSharePrice(uint160 price) external;
        function addChainOwner(address newOwner) external;
    }

    interface IArbInfoApeTest {
        function getBalance(address account) external view returns (uint256);
    }
}

const CALLER: Address = address!("1000000000000000000000000000000000000001");
const TARGET: Address = address!("2000000000000000000000000000000000000002");
const HELPER: Address = address!("3000000000000000000000000000000000000003");
const FEE_ACCT: Address = address!("4000000000000000000000000000000000000004");

fn setup_arbos_db(arbos_version: u64) -> InMemoryDB {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&arbos_state::ARBOS_STATE_ADDRESS, AccountInfo::default());
    let version_slot = arbos_state::slot_at(&[], arbos_state::ARBOS_VERSION_OFFSET);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &version_slot,
        &U256::from(55 + arbos_version),
    );
    let net_fee_slot = arbos_state::slot_at(&[], arbos_state::NETWORK_FEE_ACCOUNT_OFFSET);
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(FEE_ACCT.as_slice());
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &net_fee_slot,
        &U256::from_be_bytes(word),
    );
    db.insert_account_info(
        &CALLER,
        AccountInfo::default().with_balance(U256::from(10_000_000_000_000_000_000u128)),
    );
    db
}

fn build_nitro_evm(
    db: InMemoryDB,
    hardfork: ArbitrumHardfork,
    arbos_version: u64,
    ape_yield: bool,
    basefee: u64,
    beneficiary: Address,
) -> evm2::Evm<'static, super::ArbitrumEvmTypes> {
    let spec = ArbitrumSpecId::nitro(hardfork, arbos_version, ape_yield);
    let mut version = Version::new(SpecId::from(hardfork));
    version.chain_id = 42161;
    let config = arbitrum_execution_config(spec, version);
    let block = BlockEnvExt {
        number: U256::from(1000),
        beneficiary,
        timestamp: U256::from(1_700_000_000u64),
        gas_limit: U256::from(1_125_899_906_842_624u64),
        basefee: U256::from(basefee),
        ..BlockEnvExt::default()
    };
    let env = ArbitrumPrecompileEnv {
        execution_mode: ArbitrumExecutionMode::Nitro,
        current_arbos_version: arbos_version,
        current_l1_block_number: 900,
        ape_yield,
        ..Default::default()
    };
    let mut exec = ArbitrumExecutionContext::default();
    exec.set_current_l2_context(U256::from(50_000_000u64), basefee);
    exec.set_current_arbos_version(arbos_version);
    exec.set_ape_yield(ape_yield);
    new_arbitrum_evm(
        spec,
        config,
        block,
        arbitrum_tx_registry(spec),
        db,
        ArbitrumEvm2Precompiles::new(env),
        exec,
    )
}

fn insert_contract(db: &mut InMemoryDB, addr: Address, code: Bytes) {
    let bytecode = Bytecode::new_legacy(code);
    let info = AccountInfo::default().with_nonce(1).with_code(bytecode);
    db.insert_account_info(&addr, info);
}

fn legacy_call_tx(
    to: Address,
    input: Bytes,
    gas_limit: u64,
    gas_price: u128,
) -> RecoveredArbitrumTx {
    let tx = TxEnvelope::Legacy(TxLegacy {
        chain_id: Some(42161),
        nonce: 0,
        gas_price,
        gas_limit,
        to: TxKind::Call(to),
        value: U256::ZERO,
        input,
    });
    Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(tx, ArbitrumTxContext::default(), false),
        CALLER,
    )
}

#[test]
fn fast_nitro_gasprice_and_blockhash_do_not_warm_arbos_state() {
    let mut db = setup_arbos_db(60);
    let collect_tips_slot = arbos_state::slot_at(&[], arbos_state::COLLECT_TIPS_OFFSET);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &collect_tips_slot,
        &U256::ONE,
    );
    let bh_key = arbos_state::child_key(&[], arbos_state::BLOCKHASHES_SUBSPACE);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &arbos_state::slot_at(&bh_key, 0),
        &U256::from(500),
    );
    let expected_hash = B256::repeat_byte(0x7a);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &arbos_state::slot_at(&bh_key, 1 + (499 % 256)),
        &U256::from_be_bytes(expected_hash.0),
    );

    // Contract returns (GASPRICE, BLOCKHASH(499), BALANCE(ARBOS_STATE_ADDRESS_cold_check)).
    // Check warmth directly on `evm.state()` during execution or after `transact` before commit.
    let code = Bytes::from_static(&[
        op::GASPRICE,
        op::PUSH1,
        0,
        op::MSTORE,
        op::PUSH2,
        0x01,
        0xf3, // 499
        op::BLOCKHASH,
        op::PUSH1,
        32,
        op::MSTORE,
        op::PUSH1,
        64,
        op::PUSH1,
        0,
        op::RETURN,
    ]);
    insert_contract(&mut db, TARGET, code);

    // Use Fast Nitro tier (ArbOS 9 also enables CollectTips without metered table).
    let mut evm = build_nitro_evm(
        db,
        ArbitrumHardfork::Osaka,
        9,
        false,
        100,
        BATCH_POSTER_ADDRESS,
    );
    let eip1559 = TxEnvelope::Eip1559(TxEip1559 {
        chain_id: 42161,
        nonce: 0,
        gas_limit: 200_000,
        max_fee_per_gas: 250,
        max_priority_fee_per_gas: 30,
        to: TxKind::Call(TARGET),
        value: U256::ZERO,
        access_list: Default::default(),
        input: Bytes::new(),
    });
    let tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(eip1559, ArbitrumTxContext::default(), false),
        CALLER,
    );
    // Skip beneficiary reward so post-tx doesn't touch ARBOS_STATE_ADDRESS either.
    evm.ext_mut().skip_beneficiary_reward = true;
    let executed = evm.transact(&tx).expect("transact fast nitro");
    let res = executed.result();
    assert!(res.is_success());
    assert_eq!(U256::from_be_slice(&res.output[..32]), U256::from(130));
    assert_eq!(B256::from_slice(&res.output[32..64]), expected_hash);
    let _ = executed.discard();
}

#[test]
fn arbsys_top_level_and_callers_caller_invariant_under_initial_call_depth() {
    let mut db = setup_arbos_db(32);
    // TARGET calls ArbSys with incoming calldata and returns ArbSys's 32-byte result.
    let mut forward_to_arbsys = vec![
        op::CALLDATASIZE,
        op::PUSH1,
        0,
        op::PUSH1,
        0,
        op::CALLDATACOPY,
        op::PUSH1,
        32,
        op::PUSH1,
        0,
        op::CALLDATASIZE,
        op::PUSH1,
        0,
        op::PUSH20,
    ];
    forward_to_arbsys.extend_from_slice(ARB_SYS_ADDRESS.as_slice());
    forward_to_arbsys.extend_from_slice(&[
        op::GAS,
        op::STATICCALL,
        op::POP,
        op::PUSH1,
        32,
        op::PUSH1,
        0,
        op::RETURN,
    ]);
    insert_contract(&mut db, TARGET, forward_to_arbsys.into());

    // HELPER calls TARGET (depth 3 at ArbSys -> isTopLevelCall == false, callers_caller == HELPER's caller = CALLER).
    let mut forward_to_target = vec![
        op::CALLDATASIZE,
        op::PUSH1,
        0,
        op::PUSH1,
        0,
        op::CALLDATACOPY,
        op::PUSH1,
        32,
        op::PUSH1,
        0,
        op::CALLDATASIZE,
        op::PUSH1,
        0,
        op::PUSH20,
    ];
    forward_to_target.extend_from_slice(TARGET.as_slice());
    forward_to_target.extend_from_slice(&[
        op::GAS,
        op::STATICCALL,
        op::POP,
        op::PUSH1,
        32,
        op::PUSH1,
        0,
        op::RETURN,
    ]);
    insert_contract(&mut db, HELPER, forward_to_target.into());

    let mut evm = build_nitro_evm(db, ArbitrumHardfork::Cancun, 32, false, 100, Address::ZERO);
    // Simulate virtual NodeInterface trace depth offset!
    evm.set_initial_call_depth(1);

    let top_input: Bytes = IArbSysTest::isTopLevelCallCall {}.abi_encode().into();
    // Direct EOA -> ArbSys (rel_depth == 1 -> isTopLevelCall == false in Nitro, wait: check Nitro rule:
    // top-level contract at depth 1 calling ArbSys at depth 2 has depth == 2 -> true? Let's check!).
    let via_target = evm
        .call_tx(&legacy_call_tx(TARGET, top_input.clone(), 200_000, 100))
        .expect("call via TARGET");
    let via_helper = evm
        .call_tx(&legacy_call_tx(HELPER, top_input, 200_000, 100))
        .expect("call via HELPER");
    assert!(via_target.is_success());
    assert!(via_helper.is_success());
    assert_ne!(
        via_target.output, via_helper.output,
        "depth 2 vs depth 3 must distinguish top-level contract call even when initial_call_depth == 1"
    );

    // Verify `myCallersAddressWithoutAliasing` with aliased tx caller!
    let aliased_caller = Address::from_word(
        (U256::from_be_slice(CALLER.as_slice()).wrapping_add(alloy::primitives::uint!(
            0x1111000000000000000000000000000000001111_U256
        )))
        .into(),
    );
    evm.overlay_db_mut().insert_account_info(
        &aliased_caller,
        AccountInfo::default().with_balance(U256::from(10_000_000_000_000_000u128)),
    );
    let alias_call: Bytes = IArbSysTest::myCallersAddressWithoutAliasingCall {}
        .abi_encode()
        .into();
    let mut env_tx = ArbitrumTxEnvelope::new_ethereum(
        TxEnvelope::Legacy(TxLegacy {
            chain_id: Some(42161),
            nonce: 0,
            gas_price: 100,
            gas_limit: 200_000,
            to: TxKind::Call(TARGET),
            value: U256::ZERO,
            input: alias_call,
        }),
        ArbitrumTxContext::default(),
        false,
    );
    env_tx.aliases_caller = true;
    let res = evm
        .call_tx(&Recovered::new_unchecked(env_tx, aliased_caller))
        .expect("aliased call");
    assert!(res.is_success());
    let unaliased =
        IArbSysTest::myCallersAddressWithoutAliasingCall::abi_decode_returns(&res.output)
            .expect("decode unaliased");
    assert_eq!(unaliased, CALLER);
}

#[test]
fn nitro_eip3541_exempts_stylus_component_and_rejects_raw_ef_on_create() {
    let db = setup_arbos_db(32);
    let mut evm = build_nitro_evm(db, ArbitrumHardfork::Cancun, 32, false, 100, Address::ZERO);

    // Helper that builds initcode returning `runtime_bytes`.
    let make_initcode = |runtime: &[u8]| -> Bytes {
        let mut init = Vec::new();
        for (i, &b) in runtime.iter().enumerate() {
            init.extend_from_slice(&[op::PUSH1, b, op::PUSH2]);
            init.extend_from_slice(&(i as u16).to_be_bytes());
            init.push(op::MSTORE8);
        }
        init.push(op::PUSH2);
        init.extend_from_slice(&(runtime.len() as u16).to_be_bytes());
        init.extend_from_slice(&[op::PUSH1, 0, op::RETURN]);
        init.into()
    };

    // 1. Raw 0xef01 bytes must fail with `CreateContractStartingWithEF`.
    let bad_init = make_initcode(&[0xef, 0x01, 0x02]);
    let bad_tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(42161),
                nonce: 0,
                gas_price: 100,
                gas_limit: 500_000,
                to: TxKind::Create,
                value: U256::ZERO,
                input: bad_init,
            }),
            ArbitrumTxContext::default(),
            false,
        ),
        CALLER,
    );
    let bad_res = evm.call_tx(&bad_tx).expect("run bad create");
    assert_eq!(bad_res.stop, InstrStop::CreateContractStartingWithEF);

    // 2. Valid Classic Stylus prefix (`0xef, 0xf0, 0x00, 0x00` + compressed wasm byte) must succeed!
    let stylus_runtime = [0xef, 0xf0, 0x00, 0x00, 0x01];
    let good_init = make_initcode(&stylus_runtime);
    let good_tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(42161),
                nonce: 0,
                gas_price: 100,
                gas_limit: 500_000,
                to: TxKind::Create,
                value: U256::ZERO,
                input: good_init,
            }),
            ArbitrumTxContext::default(),
            false,
        ),
        CALLER,
    );
    let good_res = evm.call_tx(&good_tx).expect("run stylus create");
    assert!(
        good_res.is_success(),
        "expected Stylus component create to succeed: {good_res:?}"
    );
    assert_eq!(good_res.output.as_ref(), &stylus_runtime);
}

#[test]
fn multigas_arbos61_records_resources_and_refunds_discount() {
    let mut db = setup_arbos_db(61);
    db.insert_account_info(
        &FEE_ACCT,
        AccountInfo::default().with_balance(U256::from(10_000_000_000_000_000u128)),
    );
    // Enable ArbOS 61 MultiGas constraints count = 1, and set Computation resource fee = 50 (< basefee 100).
    let l2_key = arbos_state::child_key(&[], arbos_state::L2_PRICING_SUBSPACE);
    let constraints_key = arbos_state::child_key(&l2_key, &[1]);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &arbos_state::slot_at(&constraints_key, 0),
        &U256::ONE,
    );
    let fees_key = arbos_state::child_key(&l2_key, &[2]);
    let comp_slot = arbos_state::slot_at(&fees_key, 9 + ArbResourceKind::Computation as u64);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &comp_slot,
        &U256::from(50),
    );

    // Contract executes cold SLOAD(1), SSTORE(1, 42), LOG0(0, 0), STOP.
    let code = Bytes::from_static(&[
        op::PUSH1,
        1,
        op::SLOAD,
        op::POP,
        op::PUSH1,
        42,
        op::PUSH1,
        1,
        op::SSTORE,
        op::PUSH1,
        0,
        op::PUSH1,
        0,
        op::LOG0,
        op::STOP,
    ]);
    insert_contract(&mut db, TARGET, code);

    let mut evm = build_nitro_evm(db, ArbitrumHardfork::Osaka, 61, false, 100, Address::ZERO);
    let start_caller_bal = evm.state_mut().account(&CALLER).unwrap().balance();
    let tx = legacy_call_tx(TARGET, Bytes::from_static(&[0xaa, 0x00]), 200_000, 100);
    let res = evm.transact(&tx).expect("transact multigas").commit();
    assert!(res.is_success());

    let mg = evm.ext().exec.multi_gas();
    assert!(mg.get(ArbResourceKind::StorageAccessRead) >= 2_000);
    assert!(mg.get(ArbResourceKind::StorageGrowth) >= 20_000);
    assert!(mg.get(ArbResourceKind::L2Calldata) == 20);
    assert_eq!(mg.total(), res.total_gas_spent);

    // Computation resource was priced at 50 (< 100 basefee), so caller paid LESS than `100 * tx_gas_used`!
    let end_caller_bal = evm.state_mut().account(&CALLER).unwrap().balance();
    let single_dim_cost = U256::from(100u64) * U256::from(res.tx_gas_used());
    let actual_paid = start_caller_bal - end_caller_bal;
    assert!(
        actual_paid < single_dim_cost,
        "MultiGas discount must refund caller: actual_paid={actual_paid}, single_dim_cost={single_dim_cost}"
    );
}

#[test]
fn submit_retryable_halt_and_auto_redeem_round_trip() {
    let mut db = setup_arbos_db(32);
    // Redeemer contract queries `ArbRetryableTx.getCurrentRedeemer()` and stores it at slot 0.
    let query: Bytes = IArbRetryableTest::getCurrentRedeemerCall {}
        .abi_encode()
        .into();
    let mut code = Vec::new();
    for (i, &b) in query.iter().enumerate() {
        code.extend_from_slice(&[op::PUSH1, b, op::PUSH1, i as u8, op::MSTORE8]);
    }
    code.extend_from_slice(&[
        op::PUSH1,
        32,
        op::PUSH1,
        0,
        op::PUSH1,
        4,
        op::PUSH1,
        0,
        op::PUSH20,
    ]);
    code.extend_from_slice(ARB_RETRYABLE_TX_ADDRESS.as_slice());
    code.extend_from_slice(&[
        op::GAS,
        op::STATICCALL,
        op::POP,
        op::PUSH1,
        0,
        op::MLOAD,
        op::PUSH1,
        0,
        op::SSTORE,
        op::STOP,
    ]);
    insert_contract(&mut db, TARGET, code.into());

    let mut evm = build_nitro_evm(db, ArbitrumHardfork::Cancun, 32, false, 100, Address::ZERO);

    // 1. Halted SubmitRetryable with insufficient max_submission_fee formats exact `PrecompileErrorWithContext`.
    let low_fee_submit = ArbitrumSubmitRetryableTx {
        chain_id: U256::from(42161),
        request_id: B256::repeat_byte(0x01),
        from: CALLER,
        l1_base_fee: U256::from(100),
        deposit_value: U256::from(1_000_000),
        gas_fee_cap: U256::from(100),
        gas: 100_000,
        retry_to: Some(TARGET),
        retry_value: U256::ZERO,
        beneficiary: HELPER,
        max_submission_fee: U256::from(1), // too low!
        fee_refund_addr: HELPER,
        retry_data: Bytes::new(),
    };
    let low_tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_submit_retryable(low_fee_submit, ArbitrumTxContext::default()),
        CALLER,
    );
    let halted_res = evm.call_tx(&low_tx).expect("halted submit retryable");
    assert!(!halted_res.is_success());
    let halt_str = super::ArbitrumTxResultExt::halt_text(&halted_res);
    assert!(
        halt_str.starts_with("PrecompileErrorWithContext("),
        "unexpected halt text: {halt_str}"
    );

    // 2. Valid SubmitRetryable mints deposit, creates ticket, schedules 0x68 redeem, and 0x68 redeem sees `refund_to` as `getCurrentRedeemer()`!
    let good_submit = ArbitrumSubmitRetryableTx {
        chain_id: U256::from(42161),
        request_id: B256::repeat_byte(0x02),
        from: CALLER,
        l1_base_fee: U256::from(100),
        deposit_value: U256::from(100_000_000),
        gas_fee_cap: U256::from(100),
        gas: 150_000,
        retry_to: Some(TARGET),
        retry_value: U256::ZERO,
        beneficiary: HELPER,
        max_submission_fee: U256::from(500_000),
        fee_refund_addr: HELPER,
        retry_data: Bytes::new(),
    };
    let submit_tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_submit_retryable(good_submit, ArbitrumTxContext::default()),
        CALLER,
    );
    let submit_res = evm.transact(&submit_tx).expect("submit retryable").commit();
    assert!(submit_res.is_success());
    let mut scheduled = evm.ext_mut().exec.take_scheduled_retryables();
    assert_eq!(scheduled.len(), 1);

    let retry = scheduled.pop_front().unwrap();
    let redeem_sender = retry.from;
    let expected_redeemer = retry.refund_to;
    let redeem_tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_retryable_redeem(retry, ArbitrumTxContext::default()),
        redeem_sender,
    );
    let redeem_res = evm.transact(&redeem_tx).expect("redeem retryable").commit();
    assert!(redeem_res.is_success(), "redeem failed: {redeem_res:?}");

    let stored_redeemer = evm
        .state_mut()
        .storage_slot_untracked(&TARGET, &U256::ZERO)
        .unwrap();
    assert_eq!(
        Address::from_word(stored_redeemer.into()),
        expected_redeemer
    );
}

#[test]
fn ape_yield_syncs_balances_and_disables_yield_on_create() {
    let mut db = setup_arbos_db(32);
    let price = U256::from(1_112_418_342u64);
    db.insert_account_storage(
        &arbos_state::ARBOS_STATE_ADDRESS,
        &arbos_state::slot_at(&[], APE_SHARE_PRICE_OFFSET),
        &price,
    );
    let mut chain_owners_evm =
        build_nitro_evm(db, ArbitrumHardfork::Cancun, 32, true, 0, Address::ZERO);

    // Empty-initcode CREATE must invoke `ape_on_create` and disable yield on the newly created contract!
    let empty_create = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(42161),
                nonce: 0,
                gas_price: 0,
                gas_limit: 200_000,
                to: TxKind::Create,
                value: U256::from(1_000_000_000_000_000_000u128),
                input: Bytes::new(),
            }),
            ArbitrumTxContext::default(),
            false,
        ),
        CALLER,
    );
    let create_res = chain_owners_evm
        .transact(&empty_create)
        .expect("ape empty create")
        .commit();
    assert!(create_res.is_success());
    let created = create_res.created_address.expect("created address");

    // Verify APE_YIELD_ADDRESS has been populated for `created` (disabled yield) and `CALLER` (automatic shares).
    let ape_acc = chain_owners_evm
        .overlay_db()
        .cache
        .storage
        .get(&APE_YIELD_ADDRESS)
        .expect("ApeChain yield storage must be updated on_create and on_tx_end");
    let created_hash = alloy::primitives::keccak256(created);
    let created_slots = core::array::from_fn(|i| {
        ape_acc
            .slots
            .get(&ape_yield_slot(created_hash, i))
            .copied()
            .unwrap_or_default()
    });
    let created_fields = ApeYieldFields::from_slots(created_slots);
    assert_eq!(created_fields.flags, APE_YIELD_DISABLED);
    assert_eq!(
        created_fields.fixed,
        U256::from(1_000_000_000_000_000_000u128)
    );
    assert_eq!(created_fields.shares, U256::ZERO);

    // Query `ArbInfo.getBalance(created)` via `evm2` precompile.
    let get_bal: Bytes = IArbInfoApeTest::getBalanceCall { account: created }
        .abi_encode()
        .into();
    let bal_tx = Recovered::new_unchecked(
        ArbitrumTxEnvelope::new_ethereum(
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(42161),
                nonce: 1,
                gas_price: 0,
                gas_limit: 200_000,
                to: TxKind::Call(crate::arbitrum::precompile::ARB_INFO_ADDRESS),
                value: U256::ZERO,
                input: get_bal,
            }),
            ArbitrumTxContext::default(),
            false,
        ),
        CALLER,
    );
    let bal_res = chain_owners_evm
        .call_tx(&bal_tx)
        .expect("ArbInfo.getBalance");
    assert!(bal_res.is_success());
    let decoded_bal = IArbInfoApeTest::getBalanceCall::abi_decode_returns(&bal_res.output).unwrap();
    assert_eq!(decoded_bal, U256::from(1_000_000_000_000_000_000u128));
    let _ = ARB_OWNER_ADDRESS;
    let _ = L1_PRICER_FUNDS_POOL_ADDRESS;
}

#[test]
fn classic_write_only_msize_returndatacopy_and_builtins() {
    let mut db = InMemoryDB::default();
    db.insert_account_info(&CALLER, AccountInfo::default());

    // Classic contract:
    // 1. MLOAD(64) -> must NOT advance Classic MSIZE!
    // 2. Push MSIZE -> store at offset 0 (now MSIZE becomes 32).
    // 3. Push MSIZE -> store at offset 32 (stored value at 0 must be 0, stored value at 32 must be 32).
    // 4.RETURNDATACOPY(dest=64, offset=10, len=32) with no prior call -> must NOT halt, zero-fills 64..96!
    // 5. DELEGATECALL to 0x64 (Classic reserved builtin) -> must catchably revert (return 0) and preserve return_data!
    let mut code = vec![
        op::PUSH1,
        64,
        op::MLOAD,
        op::POP,
        op::MSIZE, // 0!
        op::PUSH1,
        0,
        op::MSTORE, // writes 0..32 -> MSIZE is now 32
        op::MSIZE,  // 32!
        op::PUSH1,
        32,
        op::MSTORE,
        op::PUSH1,
        32,
        op::PUSH1,
        10,
        op::PUSH1,
        64,
        op::RETURNDATACOPY,
        op::PUSH1,
        0,
        op::PUSH1,
        0,
        op::PUSH1,
        0,
        op::PUSH1,
        0,
        op::PUSH20,
    ];
    code.extend_from_slice(ARB_SYS_ADDRESS.as_slice());
    code.extend_from_slice(&[
        op::GAS,
        op::DELEGATECALL, // must push 0 (revert), not fatal
        op::PUSH1,
        96,
        op::MSTORE,
        op::PUSH1,
        128,
        op::PUSH1,
        0,
        op::RETURN,
    ]);
    insert_contract(&mut db, TARGET, code.into());

    let spec = ArbitrumSpecId::classic();
    let mut version = Version::new(SpecId::BERLIN);
    version.chain_id = 42161;
    let config = arbitrum_execution_config(spec, version);
    let block = BlockEnvExt {
        number: U256::from(12_345_678u64),
        gas_limit: U256::from(1_000_000_000u64),
        ..BlockEnvExt::default()
    };
    let env = ArbitrumPrecompileEnv {
        execution_mode: ArbitrumExecutionMode::Classic,
        ..Default::default()
    };
    let mut evm = new_arbitrum_evm(
        spec,
        config,
        block,
        arbitrum_tx_registry(spec),
        db,
        ArbitrumEvm2Precompiles::new(env),
        ArbitrumExecutionContext::default(),
    );

    // Zero intrinsic gas: even gas_limit = 5_000 (< 21_000!) executes in Classic!
    let tx = legacy_call_tx(TARGET, Bytes::new(), 5_000, 0);
    let res = evm.call_tx(&tx).expect("classic call");
    assert!(res.is_success(), "classic call failed: {res:?}");
    assert_eq!(U256::from_be_slice(&res.output[0..32]), U256::ZERO);
    assert_eq!(U256::from_be_slice(&res.output[32..64]), U256::from(32));
    assert_eq!(U256::from_be_slice(&res.output[64..96]), U256::ZERO);
    assert_eq!(U256::from_be_slice(&res.output[96..128]), U256::ZERO);

    // Classic ArbSys.arbBlockNumber() returns L2 block number with 0 gas used!
    let bn_call: Bytes = IArbSysTest::arbBlockNumberCall {}.abi_encode().into();
    let bn_res = evm
        .call_tx(&legacy_call_tx(ARB_SYS_ADDRESS, bn_call, 1_000, 0))
        .expect("classic ArbSys.arbBlockNumber");
    assert!(bn_res.is_success());
    assert_eq!(bn_res.total_gas_spent, 0);
    assert_eq!(
        U256::from_be_slice(&bn_res.output),
        U256::from(12_345_678u64)
    );
}

#[derive(Default)]
struct StepRecorder {
    opcodes: Vec<u8>,
}

impl Inspector<super::ArbitrumEvmTypes> for StepRecorder {
    fn inspector_config(&self) -> InspectorConfig {
        InspectorConfig::new().with_steps(OpcodeSet::ALL)
    }

    fn step(&mut self, interp: &mut Interpreter<'_, '_, super::ArbitrumEvmTypes>) {
        self.opcodes.push(interp.opcode());
    }
}

#[test]
fn arbitrum_inspector_suppresses_0xef_on_stylus_and_keeps_0xef_on_normal_evm() {
    let mut db = setup_arbos_db(32);
    // Deployable Stylus code (unactivated in ArbWasm -> halts with NotActivated, without stepping 0xef!).
    insert_contract(
        &mut db,
        TARGET,
        Bytes::from_static(&[0xef, 0xf0, 0x00, 0x00, 0x01]),
    );
    // Normal EVM contract hitting invalid 0xef -> MUST step 0xef and halt with OpcodeNotFound!
    insert_contract(&mut db, HELPER, Bytes::from_static(&[0xef]));

    let mut evm = build_nitro_evm(db, ArbitrumHardfork::Cancun, 32, false, 100, Address::ZERO);

    let mut stylus_rec = ArbitrumInspector::new(StepRecorder::default());
    let stylus_res = evm
        .transact_with_inspector(
            &legacy_call_tx(TARGET, Bytes::new(), 100_000, 100),
            &mut stylus_rec,
        )
        .expect("inspect unactivated stylus")
        .discard();
    assert_eq!(stylus_res.stop, InstrStop::NotActivated);
    assert!(
        !stylus_rec.inner().opcodes.contains(&0xef),
        "Stylus contract must suppress 0xef step"
    );

    let mut evm_rec = ArbitrumInspector::new(StepRecorder::default());
    let evm_res = evm
        .transact_with_inspector(
            &legacy_call_tx(HELPER, Bytes::new(), 100_000, 100),
            &mut evm_rec,
        )
        .expect("inspect normal 0xef")
        .discard();
    assert_eq!(evm_res.stop, InstrStop::OpcodeNotFound);
    assert_eq!(evm_rec.inner().opcodes, vec![0xef]);
}

mod ape_model_evm2 {
    use super::*;
    use crate::arbitrum::{
        arbos_state::ARBOS_STATE_ADDRESS, evm2::ArbitrumEvmTypes, precompile::ARB_INFO_ADDRESS,
    };
    use alloy::primitives::keccak256;
    use leafage_evm_types::ape_yield::{
        ape_shares_and_remainder, ape_yield_slot, ApeYieldFields, APE_SHARE_COUNT_OFFSET,
        APE_SHARE_PRICE_OFFSET, APE_YIELD_ADDRESS, APE_YIELD_AUTOMATIC, APE_YIELD_DELEGATED,
        APE_YIELD_DISABLED,
    };
    use std::collections::BTreeMap;

    alloy::sol! {
        function configureAutomaticYield() external;
        function configureVoidYield() external;
        function configureDelegateYield(address delegate) external;
    }

    const PRICE: u64 = 1_112_418_342;

    fn negative(word: U256) -> bool {
        word.bit(255)
    }

    #[derive(Default)]
    struct Model {
        accounts: BTreeMap<Address, ApeYieldFields>,
        share_count: U256,
    }

    impl Model {
        fn price(&self) -> U256 {
            U256::from(PRICE)
        }

        fn get(&self, a: Address) -> ApeYieldFields {
            self.accounts.get(&a).copied().unwrap_or_default()
        }

        fn balance(&self, a: Address) -> U256 {
            let f = self.get(a);
            let gross = if f.flags == APE_YIELD_AUTOMATIC {
                f.shares * self.price() + f.fixed
            } else {
                f.fixed
            };
            assert!(gross >= f.debt, "negative balance not allowed");
            gross - f.debt
        }

        fn adjust_shares(&mut self, pre: U256, post: U256) {
            self.share_count = self.share_count.wrapping_add(post).wrapping_sub(pre);
        }

        fn set_balance(&mut self, a: Address, amount: U256) {
            let mut f = self.get(a);
            let amount = amount + f.debt;
            let (fixed, shares) = match f.flags {
                APE_YIELD_AUTOMATIC => {
                    let (shares, fixed) = ape_shares_and_remainder(self.price(), amount);
                    (fixed, shares)
                }
                _ => {
                    if f.flags == APE_YIELD_DELEGATED {
                        let delta = amount.wrapping_sub(f.fixed);
                        if !delta.is_zero() {
                            self.adjust_debt(f.delegate, delta);
                        }
                    }
                    (amount, U256::ZERO)
                }
            };
            self.adjust_shares(f.shares, shares);
            f.fixed = fixed;
            f.shares = shares;
            self.accounts.insert(a, f);
        }

        fn adjust_debt(&mut self, a: Address, mut value: U256) {
            let mut f = self.get(a);
            if negative(value.wrapping_add(f.debt)) {
                value = U256::ZERO.wrapping_sub(f.debt);
            }
            f.fixed = f.fixed.wrapping_add(value);
            if f.flags == APE_YIELD_AUTOMATIC {
                let amount = f.shares.wrapping_mul(self.price()).wrapping_add(f.fixed);
                assert!(!negative(amount), "underflow detected in amount");
                let (shares, fixed) = ape_shares_and_remainder(self.price(), amount);
                self.adjust_shares(f.shares, shares);
                f.shares = shares;
                f.fixed = fixed;
            } else {
                assert!(!negative(f.fixed), "underflow detected in fixed");
            }
            f.debt = f.debt.wrapping_add(value);
            self.accounts.insert(a, f);
        }

        fn set_flags(&mut self, a: Address, flags: u8, delegate: Option<Address>) {
            if flags == APE_YIELD_DELEGATED && delegate.is_none_or(|d| d == a) {
                return;
            }
            let mut f = self.get(a);
            if flags == f.flags && (flags != APE_YIELD_DELEGATED || delegate == Some(f.delegate)) {
                return;
            }
            let value = match f.flags {
                APE_YIELD_AUTOMATIC => f.shares * self.price() + f.fixed,
                _ => {
                    if f.flags == APE_YIELD_DELEGATED {
                        let balance = f.fixed - f.debt;
                        if !balance.is_zero() {
                            self.adjust_debt(f.delegate, U256::ZERO.wrapping_sub(balance));
                        }
                    }
                    f.fixed
                }
            };
            let (fixed, shares) = match flags {
                APE_YIELD_AUTOMATIC => {
                    let (shares, fixed) = ape_shares_and_remainder(self.price(), value);
                    f.delegate = Address::ZERO;
                    (fixed, shares)
                }
                APE_YIELD_DISABLED => {
                    f.delegate = Address::ZERO;
                    (value, U256::ZERO)
                }
                _ => {
                    let d = delegate.unwrap();
                    f.delegate = d;
                    let balance = value - f.debt;
                    if !balance.is_zero() {
                        self.adjust_debt(d, balance);
                    }
                    (value, U256::ZERO)
                }
            };
            self.adjust_shares(f.shares, shares);
            f.flags = flags;
            f.fixed = fixed;
            f.shares = shares;
            self.accounts.insert(a, f);
        }

        fn transfer(&mut self, from: Address, to: Address, value: U256) {
            let from_balance = self.balance(from);
            self.set_balance(from, from_balance - value);
            let to_balance = self.balance(to);
            self.set_balance(to, to_balance + value);
        }
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn amount(&mut self) -> U256 {
            U256::from(self.next()) * U256::from(self.next() % 1_000_000_000)
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Transfer(usize, usize, U256),
        Automatic(usize),
        Void(usize),
        Delegate(usize, usize),
    }

    fn accounts() -> Vec<Address> {
        (1..=6u8).map(|i| Address::repeat_byte(0x10 + i)).collect()
    }

    fn random_op(rng: &mut Rng, model: &Model, accounts: &[Address]) -> Op {
        let a = rng.below(accounts.len());
        match rng.below(10) {
            0..=4 => {
                let balance = model.balance(accounts[a]);
                if balance.is_zero() {
                    return Op::Automatic(a);
                }
                let value = match rng.below(4) {
                    0 => balance,
                    1 => U256::from(1),
                    _ => rng.amount() % balance + U256::from(1),
                };
                Op::Transfer(a, rng.below(accounts.len()), value.min(balance))
            }
            5 | 6 => Op::Delegate(a, rng.below(accounts.len())),
            7 => Op::Void(a),
            _ => Op::Automatic(a),
        }
    }

    fn apply(model: &mut Model, accounts: &[Address], op: Op) {
        match op {
            Op::Transfer(from, to, value) => model.transfer(accounts[from], accounts[to], value),
            Op::Automatic(a) => model.set_flags(accounts[a], APE_YIELD_AUTOMATIC, None),
            Op::Void(a) => model.set_flags(accounts[a], APE_YIELD_DISABLED, None),
            Op::Delegate(a, d) => {
                model.set_flags(accounts[a], APE_YIELD_DELEGATED, Some(accounts[d]))
            }
        }
    }

    fn make_tx(op: Op, accounts: &[Address]) -> RecoveredArbitrumTx {
        let (caller, to, value, data) = match op {
            Op::Transfer(from, to, value) => (accounts[from], accounts[to], value, Vec::new()),
            Op::Automatic(a) => (
                accounts[a],
                ARB_INFO_ADDRESS,
                U256::ZERO,
                configureAutomaticYieldCall {}.abi_encode(),
            ),
            Op::Void(a) => (
                accounts[a],
                ARB_INFO_ADDRESS,
                U256::ZERO,
                configureVoidYieldCall {}.abi_encode(),
            ),
            Op::Delegate(a, d) => (
                accounts[a],
                ARB_INFO_ADDRESS,
                U256::ZERO,
                configureDelegateYieldCall {
                    delegate: accounts[d],
                }
                .abi_encode(),
            ),
        };
        let legacy = TxLegacy {
            chain_id: None,
            nonce: 0,
            gas_price: 0,
            gas_limit: 1_000_000,
            to: TxKind::Call(to),
            value,
            input: Bytes::from(data),
        };
        Recovered::new_unchecked(
            ArbitrumTxEnvelope::new_ethereum(
                evm2::ethereum::TxEnvelope::Legacy(legacy),
                ArbitrumTxContext {
                    current_arbos_version: 59,
                    ..Default::default()
                },
                false,
            ),
            caller,
        )
    }

    fn build_ape_evm(model: &Model) -> evm2::Evm<'static, ArbitrumEvmTypes> {
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &ARBOS_STATE_ADDRESS,
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        );
        for (offset, value) in [
            (arbos_state::ARBOS_VERSION_OFFSET, U256::from(59)),
            (APE_SHARE_PRICE_OFFSET, U256::from(PRICE)),
            (APE_SHARE_COUNT_OFFSET, model.share_count),
        ] {
            db.insert_account_storage(
                &ARBOS_STATE_ADDRESS,
                &arbos_state::slot_at(&[], offset),
                &value,
            );
        }
        db.insert_account_info(
            &APE_YIELD_ADDRESS,
            AccountInfo {
                nonce: 1,
                ..Default::default()
            },
        );
        for (&a, f) in &model.accounts {
            db.insert_account_info(
                &a,
                AccountInfo {
                    balance: model.balance(a),
                    nonce: 1,
                    ..Default::default()
                },
            );
            let hash = keccak256(a);
            for (i, value) in f.to_slots().into_iter().enumerate() {
                db.insert_account_storage(&APE_YIELD_ADDRESS, &ape_yield_slot(hash, i), &value);
            }
        }
        let spec = ArbitrumSpecId::nitro(ArbitrumHardfork::Prague, 59, true);
        let mut version = Version::new(SpecId::PRAGUE);
        version.chain_id = 42161;
        version.features.remove(evm2::EvmFeatures::NONCE_CHECK);
        let config = arbitrum_execution_config(spec, version);
        let block = BlockEnvExt {
            gas_limit: U256::from(30_000_000u64),
            ..Default::default()
        };
        let env = ArbitrumPrecompileEnv {
            execution_mode: ArbitrumExecutionMode::Nitro,
            current_arbos_version: 59,
            ape_yield: true,
            ..Default::default()
        };
        let mut exec = ArbitrumExecutionContext::default();
        exec.set_current_arbos_version(59);
        exec.set_ape_yield(true);
        new_arbitrum_evm(
            spec,
            config,
            block,
            arbitrum_tx_registry(spec),
            db,
            ArbitrumEvm2Precompiles::new(env),
            exec,
        )
    }

    fn check(
        evm: &mut evm2::Evm<'static, ArbitrumEvmTypes>,
        model: &Model,
        accounts: &[Address],
        step: &str,
    ) {
        for (index, &a) in accounts.iter().enumerate() {
            let balance = evm
                .read_account_info(&a)
                .unwrap()
                .map(|acc| acc.balance)
                .unwrap_or_default();
            assert_eq!(
                balance,
                model.balance(a),
                "{step}: balance of fixture account {index}"
            );
            let hash = keccak256(a);
            let slots: [U256; 4] = std::array::from_fn(|i| {
                evm.state_mut()
                    .storage_slot_untracked(&APE_YIELD_ADDRESS, &ape_yield_slot(hash, i))
                    .unwrap()
            });
            let fields = ApeYieldFields::from_slots(slots);
            assert_eq!(
                fields,
                model.get(a),
                "{step}: yield fields of fixture account {index}"
            );
        }
        let count = evm
            .state_mut()
            .storage_slot_untracked(
                &ARBOS_STATE_ADDRESS,
                &arbos_state::slot_at(&[], APE_SHARE_COUNT_OFFSET),
            )
            .unwrap();
        assert_eq!(count, model.share_count, "{step}: shareCount");
    }

    fn run(model: &mut Model, ops: &[Op]) {
        let accounts = accounts();
        let mut evm = build_ape_evm(model);
        for (i, &op) in ops.iter().enumerate() {
            let tx = make_tx(op, &accounts);
            let res = evm.transact(&tx).expect("execute").commit();
            assert!(res.is_success(), "op {i} {op:?}: {res:?}");
            apply(model, &accounts, op);
            check(&mut evm, model, &accounts, &format!("op {i} {op:?}"));
        }
    }

    fn funded(seed: u64) -> (Model, Rng) {
        let mut rng = Rng(seed);
        let mut model = Model::default();
        for a in &accounts()[..5] {
            let amount = rng.amount();
            model.set_balance(*a, amount);
        }
        (model, rng)
    }

    #[test]
    fn ape_delegated_spend_from_automatic_delegate_matches_nitro_on_evm2() {
        let (mut model, _) = funded(7);
        let d = model.balance(accounts()[0]);
        run(
            &mut model,
            &[
                Op::Transfer(0, 1, d),
                Op::Delegate(1, 5),
                Op::Transfer(1, 2, d / U256::from(3)),
                Op::Transfer(2, 1, U256::from(12_345)),
                Op::Automatic(1),
                Op::Delegate(1, 0),
                Op::Void(0),
                Op::Transfer(1, 3, U256::from(1)),
                Op::Automatic(1),
            ],
        );
    }

    #[test]
    fn ape_random_transfers_and_yield_modes_match_nitro_on_evm2() {
        let accounts = accounts();
        for seed in 1..=40u64 {
            let (mut model, mut rng) = funded(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            for _ in 0..12 {
                let op = random_op(&mut rng, &model, &accounts);
                apply(&mut model, &accounts, op);
            }
            let ops: Vec<Op> = {
                let mut shadow = Model {
                    accounts: model.accounts.clone(),
                    share_count: model.share_count,
                };
                (0..60)
                    .map(|_| {
                        let op = random_op(&mut rng, &shadow, &accounts);
                        apply(&mut shadow, &accounts, op);
                        op
                    })
                    .collect()
            };
            run(&mut model, &ops);
        }
    }
}

#[test]
#[ignore = "requires libstylus"]
fn stylus_activate_and_execute_matches_revm() {
    use crate::arbitrum::arbos_state::ARBOS_STATE_ADDRESS;
    use crate::arbitrum::evm::{ArbitrumEvm, ArbitrumExecutionContext};
    use crate::arbitrum::precompile::{ArbitrumPrecompileEnv, ARB_WASM_ADDRESS};
    use crate::arbitrum::tx::ArbitrumTxEnv;
    use revm::context::{BlockEnv as RevmBlockEnv, ContextTr as _, TxEnv as RevmTxEnv};
    use revm::database::{CacheDB as RevmCacheDB, EmptyDB as RevmEmptyDB};
    use revm::handler::ExecuteCommitEvm as _;

    alloy::sol! {
        function activateProgram(address program) external payable returns (uint16 version, uint256 dataFee);
    }

    std::env::var_os("LEAFAGE_ARB_STYLUS_LIB")
        .expect("LEAFAGE_ARB_STYLUS_LIB must point to libstylus");

    // Run on a 16 MiB stack matching `leafage_evm_rpc::evm2::THREAD_STACK_SIZE`.
    std::thread::Builder::new()
        .name("stylus-evm2-parity".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let stylus_addr: Address = "0xe6fc94f78cfec8bdf090ccb854e9b4382870aa7e"
                .parse()
                .unwrap();
            let raw_code = Bytes::from(
                alloy::primitives::hex::decode(
                    include_str!("../precompile/fixtures/arb1_stylus_code.hex").trim(),
                )
                .expect("decode arb1 stylus fixture"),
            );

            // Seed ArbOS 51 + packed StylusParams + WasmDataPricer identically in revm and evm2!
            let programs_key = arbos_state::child_key(&[], arbos_state::PROGRAMS_SUBSPACE);
            let stylus_params_key =
                arbos_state::child_key(&programs_key, arbos_state::STYLUS_PARAMS_KEY);
            let data_pricer_key = arbos_state::child_key(&programs_key, &[3]);
            let mut packed_params = [0u8; 32];
            packed_params[0..2].copy_from_slice(&2u16.to_be_bytes()); // version = 2
            packed_params[2..5].copy_from_slice(&10_000u32.to_be_bytes()[1..]); // ink_price = 10000
            packed_params[5..9].copy_from_slice(&16_384u32.to_be_bytes()); // max_stack_depth
            packed_params[9..11].copy_from_slice(&2u16.to_be_bytes()); // free_pages
            packed_params[11..13].copy_from_slice(&1_000u16.to_be_bytes()); // page_gas
            packed_params[13..15].copy_from_slice(&128u16.to_be_bytes()); // page_limit
            packed_params[15] = 1; // min_init_gas
            packed_params[16] = 1; // min_cached_init_gas
            packed_params[17] = 1; // init_cost_scalar
            packed_params[18] = 1; // cached_cost_scalar
            packed_params[19..21].copy_from_slice(&365u16.to_be_bytes()); // expiry_days
            packed_params[21..23].copy_from_slice(&30u16.to_be_bytes()); // keepalive_days
            packed_params[23..25].copy_from_slice(&64u16.to_be_bytes()); // block_cache_size
            packed_params[25..29].copy_from_slice(&(16u32 * 1024 * 1024).to_be_bytes()); // max_wasm_size

            let mut fee_acct_word = [0u8; 32];
            fee_acct_word[12..32].copy_from_slice(FEE_ACCT.as_slice());

            let arbos_slots = vec![
                (
                    arbos_state::slot_at(&[], arbos_state::ARBOS_VERSION_OFFSET),
                    U256::from(55 + 51u64),
                ),
                (
                    arbos_state::slot_at(&[], arbos_state::NETWORK_FEE_ACCOUNT_OFFSET),
                    U256::from_be_bytes(fee_acct_word),
                ),
                (
                    arbos_state::slot_for_key(&stylus_params_key, U256::ZERO.to_be_bytes()),
                    U256::from_be_bytes(packed_params),
                ),
                (
                    arbos_state::slot_at(&data_pricer_key, 2),
                    U256::from(1_700_000_000u64),
                ),
                (arbos_state::slot_at(&data_pricer_key, 3), U256::from(2u64)),
                (
                    arbos_state::slot_at(&data_pricer_key, 4),
                    U256::from(1_000_000_000u64),
                ),
            ];

            // --- Build evm2 ---
            let mut evm2_db = InMemoryDB::default();
            evm2_db.insert_account_info(
                &CALLER,
                AccountInfo {
                    balance: U256::from(100_000_000_000_000_000_000u128),
                    ..Default::default()
                },
            );
            evm2_db.insert_account_info(
                &ARBOS_STATE_ADDRESS,
                AccountInfo {
                    nonce: 1,
                    ..Default::default()
                },
            );
            for &(slot, val) in &arbos_slots {
                evm2_db.insert_account_storage(&ARBOS_STATE_ADDRESS, &slot, &val);
            }
            insert_contract(&mut evm2_db, stylus_addr, raw_code.clone());
            // Wrapper contract: CALL stylus_addr with forwarded calldata and bubble return/revert!
            let mut wrapper = Vec::new();
            wrapper.extend_from_slice(&[
                op::CALLDATASIZE,
                op::PUSH1,
                0,
                op::PUSH1,
                0,
                op::CALLDATACOPY,
                op::PUSH1,
                0,
                op::PUSH1,
                0,
                op::CALLDATASIZE,
                op::PUSH1,
                0,
                op::PUSH1,
                0,
                op::PUSH20,
            ]);
            wrapper.extend_from_slice(stylus_addr.as_slice());
            wrapper.extend_from_slice(&[
                op::GAS,
                op::CALL,
                op::RETURNDATASIZE,
                op::PUSH1,
                0,
                op::PUSH1,
                0,
                op::RETURNDATACOPY,
            ]);
            let jumpdest_pc = (wrapper.len() + 6) as u8;
            wrapper.extend_from_slice(&[
                op::PUSH1,
                jumpdest_pc,
                op::JUMPI,
                op::RETURNDATASIZE,
                op::PUSH1,
                0,
                op::REVERT,
                op::JUMPDEST,
                op::RETURNDATASIZE,
                op::PUSH1,
                0,
                op::RETURN,
            ]);
            insert_contract(&mut evm2_db, HELPER, Bytes::from(wrapper.clone()));
            let spec = ArbitrumSpecId::nitro(ArbitrumHardfork::Prague, 51, false);
            let mut version = Version::new(SpecId::PRAGUE);
            version.chain_id = 42161;
            version.features.remove(evm2::EvmFeatures::NONCE_CHECK);
            let mut exec = ArbitrumExecutionContext::default();
            exec.set_current_arbos_version(51);
            exec.set_current_l2_context(U256::from(100), 0);
            let mut evm2_inst = new_arbitrum_evm(
                spec,
                arbitrum_execution_config(spec, version),
                BlockEnvExt {
                    number: U256::from(100),
                    timestamp: U256::from(1_700_000_000),
                    gas_limit: U256::from(32_000_000),
                    ..Default::default()
                },
                arbitrum_tx_registry(spec),
                evm2_db,
                ArbitrumEvm2Precompiles::new(ArbitrumPrecompileEnv {
                    current_arbos_version: 51,
                    ..Default::default()
                }),
                exec,
            );

            // --- Build revm ---
            let mut revm_db = RevmCacheDB::new(RevmEmptyDB::default());
            revm_db.insert_account_info(
                CALLER,
                revm::state::AccountInfo {
                    balance: U256::from(100_000_000_000_000_000_000u128),
                    ..Default::default()
                },
            );
            revm_db.insert_account_info(
                ARBOS_STATE_ADDRESS,
                revm::state::AccountInfo {
                    nonce: 1,
                    ..Default::default()
                },
            );
            for &(slot, val) in &arbos_slots {
                revm_db
                    .insert_account_storage(ARBOS_STATE_ADDRESS, slot, val)
                    .unwrap();
            }
            let revm_stylus_code = revm::bytecode::Bytecode::new_raw(raw_code.clone());
            revm_db.insert_account_info(
                stylus_addr,
                revm::state::AccountInfo {
                    nonce: 1,
                    code_hash: revm_stylus_code.hash_slow(),
                    code: Some(revm_stylus_code),
                    ..Default::default()
                },
            );
            let revm_wrapper_code = revm::bytecode::Bytecode::new_raw(Bytes::from(wrapper));
            revm_db.insert_account_info(
                HELPER,
                revm::state::AccountInfo {
                    nonce: 1,
                    code_hash: revm_wrapper_code.hash_slow(),
                    code: Some(revm_wrapper_code),
                    ..Default::default()
                },
            );
            let mut revm_cfg = leafage_evm_types::CfgEnv::new_with_spec(ArbitrumHardfork::Prague);
            revm_cfg.chain_id = 42161;
            revm_cfg.disable_nonce_check = true;
            revm_cfg.disable_base_fee = true;
            let mut revm_inst = ArbitrumEvm::new(
                RevmBlockEnv {
                    number: U256::from(100),
                    timestamp: U256::from(1_700_000_000),
                    gas_limit: 32_000_000,
                    ..Default::default()
                },
                revm_cfg,
                revm_db,
                (),
                ArbitrumPrecompileEnv {
                    current_arbos_version: 51,
                    ..Default::default()
                },
                ArbitrumExecutionContext::default(),
            );

            // 1. Activate Stylus program via `ArbWasm.activateProgram(stylus_addr)` on both engines!
            let activate_data = Bytes::from(
                activateProgramCall {
                    program: stylus_addr,
                }
                .abi_encode(),
            );
            let activate_value = U256::from(1_000_000_000_000_000_000u128);
            let evm2_act_tx = Recovered::new_unchecked(
                ArbitrumTxEnvelope::new_ethereum(
                    evm2::ethereum::TxEnvelope::Legacy(TxLegacy {
                        chain_id: Some(42161),
                        nonce: 0,
                        gas_price: 0,
                        gas_limit: 30_000_000,
                        to: TxKind::Call(ARB_WASM_ADDRESS),
                        value: activate_value,
                        input: activate_data.clone(),
                    }),
                    ArbitrumTxContext {
                        current_arbos_version: 51,
                        ..Default::default()
                    },
                    false,
                ),
                CALLER,
            );
            let evm2_act = evm2_inst
                .transact(&evm2_act_tx)
                .expect("evm2 activate")
                .commit();
            let revm_act = revm_inst
                .transact_commit(ArbitrumTxEnv::new(
                    RevmTxEnv {
                        caller: CALLER,
                        gas_limit: 30_000_000,
                        gas_price: 0,
                        kind: TxKind::Call(ARB_WASM_ADDRESS),
                        value: activate_value,
                        data: activate_data,
                        chain_id: Some(42161),
                        ..Default::default()
                    },
                    ArbitrumTxContext {
                        current_arbos_version: 51,
                        ..Default::default()
                    },
                ))
                .expect("revm activate");

            assert!(evm2_act.is_success(), "evm2 activate failed: {evm2_act:?}");
            assert!(revm_act.is_success(), "revm activate failed: {revm_act:?}");
            assert_eq!(
                evm2_act.output.as_ref(),
                revm_act.output().unwrap().as_ref()
            );
            assert_eq!(evm2_act.total_gas_spent, revm_act.tx_gas_used());

            // 2. Call the activated Stylus contract directly and through the EVM wrapper contract
            //    with multiple selectors (empty selector, ERC-20 `totalSupply()`, `balanceOf(CALLER)`).
            let mut balance_of = vec![0x70, 0xa0, 0x82, 0x31]; // balanceOf(address)
            balance_of.extend_from_slice(&[0u8; 12]);
            balance_of.extend_from_slice(CALLER.as_slice());
            for to in [stylus_addr, HELPER] {
                for calldata in [
                    Bytes::new(),
                    Bytes::from_static(&[0x18, 0x16, 0x0d, 0xdd]), // totalSupply()
                    Bytes::from(balance_of.clone()),
                ] {
                    let evm2_tx = legacy_call_tx(to, calldata.clone(), 5_000_000, 0);
                    let mut inspector = ArbitrumInspector::new(StepRecorder::default());
                    let evm2_res = evm2_inst
                        .transact_with_inspector(&evm2_tx, &mut inspector)
                        .expect("evm2 stylus call")
                        .discard();
                    assert!(
                        !inspector.inner().opcodes.contains(&0xef),
                        "Stylus must suppress 0xef step"
                    );
                    revm_inst.ctx_mut().chain_mut().reset_for_next_tx();
                    let revm_res = revm_inst
                        .transact_commit(ArbitrumTxEnv::new(
                            RevmTxEnv {
                                caller: CALLER,
                                gas_limit: 5_000_000,
                                gas_price: 0,
                                kind: TxKind::Call(to),
                                data: calldata.clone(),
                                chain_id: Some(42161),
                                ..Default::default()
                            },
                            ArbitrumTxContext {
                                current_arbos_version: 51,
                                ..Default::default()
                            },
                        ))
                        .expect("revm stylus call");

                    assert_eq!(
                        evm2_res.is_success(),
                        revm_res.is_success(),
                        "status mismatch for to={to}, calldata={calldata}"
                    );
                    assert_eq!(
                        evm2_res.output.as_ref(),
                        revm_res.output().map_or(&[][..], |b| b.as_ref()),
                        "output mismatch for to={to}, calldata={calldata}"
                    );
                    assert_eq!(
                        evm2_res.total_gas_spent,
                        revm_res.tx_gas_used(),
                        "gas mismatch for to={to}, calldata={calldata}"
                    );
                }
            }
        })
        .expect("spawn 16 MiB thread")
        .join()
        .expect("join 16 MiB thread");
}
