//! In-process end-to-end smoke test: a real RocksDB-backed StateTree
//! with in-memory diff layers, served over a real jsonrpsee HTTP server,
//! exercised through the client traits. Covers the multicall shared
//! request cache, the native-token sentinel path and the estimateGas
//! binary search over the request-scoped cache.

use alloy::primitives::keccak256;
use alloy::rpc::types::state::{AccountOverride, StateOverride};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy_hardforks::mainnet::MAINNET_AMSTERDAM_TIMESTAMP;
use jsonrpsee::http_client::HttpClientBuilder;
use leafage_evm_rpc::{ApiBuilder, DebankApiClient, EthApiClient, MultiChainCfgEnv};
use leafage_evm_storage::{
    EvmStorageWrite, MultiStorage, StateDBProvider, StateDBWrapper, StateTree, StateTreeConfig,
};
use leafage_evm_types::{
    AccountStorageDiff, Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff,
    Bytes, CallRequest, CfgEnv, IndexValuePair, MainnetSpecId, NewAccount, NewCode, H256, U256,
};
use std::sync::Arc;
use std::time::Duration;

const ONE_ETH: u128 = 1_000_000_000_000_000_000;

fn block_info(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
    let mut info = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    info.inner.header.hash = hash;
    info.inner.header.inner.number = number;
    info.inner.header.inner.parent_hash = parent_hash;
    info.inner.header.inner.gas_limit = 30_000_000;
    info
}

fn h(n: u8) -> H256 {
    H256::repeat_byte(n)
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_smoke_over_layered_state() {
    let db_path = std::env::temp_dir().join(format!(
        "leafage-e2e-smoke-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();

    let alice = Address::repeat_byte(0x11);
    let bob = Address::repeat_byte(0x22);

    // Genesis holds alice with 1 ETH; committed straight to the DB.
    let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
    let mut genesis_diff = BlockStorageDiff::default();
    genesis_diff.new_accounts.push(NewAccount {
        address: keccak256(alice.as_slice()),
        balance: U256::from(ONE_ETH),
        nonce: 0,
        code_hash: H256::ZERO,
    });
    // At gasPrice 1 wei, a 100 ETH balance affords more than u64::MAX gas.
    let whale = Address::repeat_byte(0x44);
    genesis_diff.new_accounts.push(NewAccount {
        address: keccak256(whale.as_slice()),
        balance: U256::from(100 * ONE_ETH),
        nonce: 0,
        code_hash: H256::ZERO,
    });
    // `GAS; PUSH4 20_000_000; LT; PUSH1 15; JUMPI; PUSH1 0; PUSH1 0;
    // REVERT; JUMPDEST; STOP`: succeeds only with more than 20M gas
    // left, above the EIP-7825 per-tx cap of 2^24.
    let gas_gate = Address::repeat_byte(0x33);
    let gas_gate_code = Bytes::from(vec![
        0x5a, 0x63, 0x01, 0x31, 0x2d, 0x00, 0x10, 0x60, 0x0f, 0x57, 0x60, 0x00, 0x60, 0x00, 0xfd,
        0x5b, 0x00,
    ]);
    genesis_diff.new_codes.push(NewCode {
        code_hash: keccak256(&gas_gate_code),
        code: gas_gate_code.clone(),
    });
    genesis_diff.new_accounts.push(NewAccount {
        address: keccak256(gas_gate.as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: keccak256(&gas_gate_code),
    });
    let genesis = block_info(0, h(0xaa), H256::ZERO);
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(genesis, genesis_diff)
    .unwrap();

    // Two empty diff layers on top keep reads walking the in-memory chain.
    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
    tree.update_block(block_info(1, h(0xbb), h(0xaa)), BlockStorageDiff::default())
        .unwrap();
    let mut head = block_info(2, h(0xcc), h(0xbb));
    head.inner.header.inner.timestamp = MAINNET_AMSTERDAM_TIMESTAMP - 1;
    tree.update_block(head, BlockStorageDiff::default())
        .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 1;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let addr = "127.0.0.1:18549";
    // Cap EVM execution at 2 so requests exercise the limiter path.
    let handle = ApiBuilder::new(tree.clone(), MultiChainCfgEnv::Mainnet(cfg))
        .with_ethereum_forks(true)
        .with_evm_exec_concurrency(2)
        .build_and_run(
            addr,
            100,
            Duration::from_secs(10),
            false,
            false,
            "e2e-test".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();

    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    assert_eq!(
        EthApiClient::chain_id(&client).await.unwrap(),
        U256::from(1u64)
    );

    let latest = DebankApiClient::get_latest_block(&client).await.unwrap();
    assert_eq!(latest.height, 2u64);

    // balanceOf(alice) against the native-token sentinel.
    let mut balance_of = vec![0x70u8, 0xa0, 0x82, 0x31, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    balance_of.extend_from_slice(alice.as_slice());
    let sentinel: Address = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
        .parse()
        .unwrap();
    let balance_req = CallRequest {
        inner: TransactionRequest::default()
            .to(sentinel)
            .input(TransactionInput::new(Bytes::from(balance_of))),
        other: Default::default(),
    };
    // Plain value transfer to an empty account (goes through the EVM).
    let transfer_req = CallRequest {
        inner: TransactionRequest::default()
            .from(alice)
            .to(bob)
            .value(U256::from(1u64)),
        other: Default::default(),
    };

    // The repeated balance call exercises the shared request cache.
    let resp = DebankApiClient::contract_multi_call(
        &client,
        vec![
            balance_req.clone(),
            transfer_req.clone(),
            balance_req.clone(),
        ],
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(resp.stats.success, "multicall failed: {:?}", resp.results);
    assert_eq!(resp.results.len(), 3);
    let expected_balance = Bytes::from(U256::from(ONE_ETH).to_be_bytes::<32>().to_vec());
    assert_eq!(resp.results[0].result, expected_balance);
    assert_eq!(resp.results[2].result, expected_balance);
    assert_eq!(resp.results[1].code, 0);

    // estimateGas of a plain transfer resolves to the intrinsic cost.
    let gas = DebankApiClient::estimate_gas(&client, transfer_req.clone(), None, None)
        .await
        .unwrap();
    assert_eq!(gas, U256::from(21_000u64));

    // The identity precompile has no account code but needs gas beyond the stipend.
    let mut identity = transfer_req.clone();
    identity.inner.to = Some(Address::with_last_byte(4).into());
    identity.inner.gas = Some(21_000);
    assert!(DebankApiClient::estimate_gas(&client, identity, None, None)
        .await
        .is_err());

    // A request gas above the estimate cap is clamped to the cap, so a
    // call that needs 20M gas fails instead of estimating past 2^24.
    let gas_gate_req = CallRequest {
        inner: TransactionRequest::default()
            .from(alice)
            .to(gas_gate)
            .gas_limit(30_000_000),
        other: Default::default(),
    };
    let res = DebankApiClient::estimate_gas(&client, gas_gate_req.clone(), None, None).await;
    assert!(res.is_err(), "estimated past the cap: {res:?}");

    // Reuse the same post-state across the fork. Only the first transfer creates Bob.
    let amsterdam = Some(leafage_evm_types::BlockOverrides {
        time: Some(MAINNET_AMSTERDAM_TIMESTAMP),
        ..Default::default()
    });
    let estimate = |tx| DebankApiClient::estimate_gas(&client, tx, None, amsterdam.clone());
    for (to, value, expected) in [(alice, 1, 12_000), (bob, 0, 15_000), (whale, 1, 21_000)] {
        let mut tx = transfer_req.clone();
        tx.inner.to = Some(to.into());
        tx.inner.value = Some(U256::from(value));
        assert_eq!(estimate(tx).await.unwrap(), U256::from(expected));
    }
    let batch = DebankApiClient::simulate_transactions(
        &client,
        vec![transfer_req.clone(), transfer_req.clone(), gas_gate_req],
        None,
        amsterdam.clone(),
    )
    .await
    .unwrap();
    assert_eq!(batch.results[0].gas_used, 204_600);
    assert_eq!(batch.results[1].gas_used, 21_000);
    assert_eq!(
        batch.results[2].code,
        leafage_evm_types::DebankErrorCode::EvmRevert as i32
    );
    assert_eq!(
        estimate(transfer_req.clone()).await.unwrap(),
        U256::from(204_600)
    );
    let mut capped = transfer_req;
    capped.inner.gas = Some(21_000);
    assert!(estimate(capped).await.is_err());

    // Return 11,000 zero bytes as code. State gas alone exceeds the execution cap.
    let deploy = CallRequest {
        inner: TransactionRequest::default()
            .from(alice)
            .input(TransactionInput::new(Bytes::from_static(&[
                0x61, 0x2a, 0xf8, 0x5f, 0xf3,
            ]))),
        other: Default::default(),
    };
    assert!(estimate(deploy).await.unwrap() > U256::from(1 << 24));

    // gas = u64::MAX with gasPrice = 1 wei from a 100 ETH account: the
    // caller allowance saturates instead of panicking, and the estimate
    // matches the same call without gas fields. The non-empty input
    // skips the plain-transfer shortcut so the allowance is computed.
    let whale_call = TransactionRequest::default()
        .from(whale)
        .to(bob)
        .input(TransactionInput::new(Bytes::from(vec![0x01])));
    let baseline = DebankApiClient::estimate_gas(
        &client,
        CallRequest {
            inner: whale_call.clone(),
            other: Default::default(),
        },
        None,
        None,
    )
    .await
    .unwrap();
    let max_gas = DebankApiClient::estimate_gas(
        &client,
        CallRequest {
            inner: whale_call.gas_limit(u64::MAX).gas_price(1),
            other: Default::default(),
        },
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(max_gas, baseline);

    handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}

/// Runtime code `PUSH1 0; SLOAD; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0;
/// RETURN` returning storage slot 0, plus trailing never-executed
/// bytes so each contract gets a distinct code hash.
fn sload0_code(n: u8) -> Bytes {
    let mut code = vec![
        0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ];
    code.extend_from_slice(&[n; 4]);
    Bytes::from(code)
}

fn word(n: u64) -> Bytes {
    Bytes::from(U256::from(n).to_be_bytes::<32>().to_vec())
}

/// Multicall over real contracts: the account/code prefetch that warms
/// the request cache before the serial call loop must return the same
/// results as the on-demand path, and must never replace entries put in
/// place by state overrides (code override and storage-diff override).
#[tokio::test(flavor = "multi_thread")]
async fn multicall_prefetch_matches_scalar_semantics() {
    let db_path = std::env::temp_dir().join(format!(
        "leafage-e2e-multicall-prefetch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();

    let alice = Address::repeat_byte(0x11);
    let bob = Address::repeat_byte(0x22);
    let contract = |n: u8| Address::repeat_byte(0x40 + n);

    // Genesis: 6 contracts, each with distinct code and storage slot
    // 0 = n + 100, committed straight to the DB. Alice deliberately
    // lands in the in-memory diff layer of block 1 instead: the DB
    // decode path rewrites a zero code hash to KECCAK_EMPTY, but diff
    // layers serve the raw `NewAccount` value, which is where the
    // prefetch/lazy divergence is observable.
    let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
    let mut genesis_diff = BlockStorageDiff::default();
    for n in 0..6u8 {
        let code = sload0_code(n);
        genesis_diff.new_codes.push(NewCode {
            code_hash: keccak256(&code),
            code: code.clone(),
        });
        genesis_diff.new_accounts.push(NewAccount {
            address: keccak256(contract(n).as_slice()),
            balance: U256::ZERO,
            nonce: 1,
            code_hash: keccak256(&code),
        });
        genesis_diff.storage_diffs.push(AccountStorageDiff {
            address: keccak256(contract(n).as_slice()),
            diffs: vec![IndexValuePair {
                index: keccak256([0u8; 32]),
                value: U256::from(n as u64 + 100),
            }],
        });
    }
    // contract(6): `CALLER; EXTCODEHASH; MSTORE; RETURN` — alice is
    // stored with a raw zero code hash, and the prefetch must expose it
    // to the EVM unchanged instead of normalizing it to KECCAK_EMPTY
    // the way the lazy load_account path never does.
    let extcodehash_code = Bytes::from(vec![
        0x33, 0x3f, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]);
    genesis_diff.new_codes.push(NewCode {
        code_hash: keccak256(&extcodehash_code),
        code: extcodehash_code.clone(),
    });
    genesis_diff.new_accounts.push(NewAccount {
        address: keccak256(contract(6).as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: keccak256(&extcodehash_code),
    });
    let genesis = block_info(0, h(0xaa), H256::ZERO);
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(genesis, genesis_diff)
    .unwrap();

    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
    // Alice — an EOA whose stored code hash is literally zero — enters
    // through block 1's diff so reads hit the diff layer, not the DB.
    let mut layer1_diff = BlockStorageDiff::default();
    layer1_diff.new_accounts.push(NewAccount {
        address: keccak256(alice.as_slice()),
        balance: U256::from(ONE_ETH),
        nonce: 0,
        code_hash: H256::ZERO,
    });
    tree.update_block(block_info(1, h(0xbb), h(0xaa)), layer1_diff)
        .unwrap();
    tree.update_block(block_info(2, h(0xcc), h(0xbb)), BlockStorageDiff::default())
        .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::AMSTERDAM);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 1;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let addr = "127.0.0.1:18551";
    let handle = ApiBuilder::new(tree.clone(), MultiChainCfgEnv::Mainnet(cfg))
        .build_and_run(
            addr,
            100,
            Duration::from_secs(10),
            false,
            false,
            "e2e-test".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    // contract(0): code overridden to `PUSH1 42; ... RETURN` -> 42.
    // contract(1): storage slot 0 overridden via state_diff -> 999.
    let mut overrides = StateOverride::default();
    overrides.insert(
        contract(0),
        AccountOverride {
            code: Some(Bytes::from(vec![
                0x60, 0x2a, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
            ])),
            ..Default::default()
        },
    );
    let mut slot_diff = alloy::primitives::map::B256HashMap::default();
    slot_diff.insert(H256::ZERO, U256::from(999u64).into());
    overrides.insert(
        contract(1),
        AccountOverride {
            state_diff: Some(slot_diff),
            ..Default::default()
        },
    );

    let call = |to: Address| CallRequest {
        inner: TransactionRequest::default().from(alice).to(to),
        other: Default::default(),
    };
    let mut requests: Vec<CallRequest> = (0..6u8).map(|n| call(contract(n))).collect();
    // An EOA callee (no code) and a value transfer to a nonexistent
    // account keep None/empty accounts on the prefetch path.
    requests.push(call(alice));
    requests.push(CallRequest {
        inner: TransactionRequest::default()
            .from(alice)
            .to(bob)
            .value(U256::from(1u64)),
        other: Default::default(),
    });
    // EXTCODEHASH(CALLER) with alice as caller: her stored code hash
    // is literally zero and must survive the prefetch unnormalized.
    requests.push(call(contract(6)));

    let resp = DebankApiClient::contract_multi_call(
        &client,
        requests,
        None,
        None,
        Some(overrides),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert!(resp.stats.success, "multicall failed: {:?}", resp.results);
    assert_eq!(resp.results.len(), 9);
    assert_eq!(resp.results[0].result, word(42), "code override clobbered");
    assert_eq!(
        resp.results[1].result,
        word(999),
        "storage override clobbered"
    );
    for n in 2..6usize {
        assert_eq!(resp.results[n].result, word(n as u64 + 100), "call {n}");
    }
    assert_eq!(resp.results[6].result, Bytes::default());
    assert_eq!(resp.results[7].code, 0);
    // eth_call never prefetches, so it pins the lazy load_account
    // semantics the prefetched multicall must reproduce byte for byte.
    let lazy = EthApiClient::call(
        &client,
        call(contract(6)),
        BlockId::Number(BlockNumberOrTag::Latest),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        resp.results[8].result, lazy,
        "prefetched EXTCODEHASH diverged from the lazy path"
    );
    assert_eq!(
        resp.results[8].result,
        word(0),
        "zero code_hash was normalized on the way into the cache"
    );

    handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}

#[tokio::test(flavor = "multi_thread")]
async fn proxy_and_erc20_mapping_prefetch_matches_scalar_eth_call_over_archive_v4() {
    use leafage_evm_storage::{init_archive_schema, set_inverted_block_encoding, ArchiveSchema};
    use leafage_evm_types::{BlockType, DebankBlockContext};

    let db_path = std::env::temp_dir().join(format!(
        "leafage-e2e-v4-proxy-prefetch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();
    init_archive_schema(&db_path, ArchiveSchema::V4).unwrap();
    set_inverted_block_encoding(true);

    let eip1967_impl_slot_bytes: [u8; 32] = [
        0x36, 0x08, 0x94, 0xa1, 0x3b, 0xa1, 0xa3, 0x21, 0x06, 0x67, 0xc8, 0x28, 0x49, 0x2d, 0xb9,
        0x8d, 0xca, 0x3e, 0x20, 0x76, 0xcc, 0x37, 0x35, 0xa9, 0x20, 0xa3, 0xca, 0x50, 0x5d, 0x38,
        0x2b, 0xbc,
    ];
    let eip1967_impl_slot = U256::from_be_bytes(eip1967_impl_slot_bytes);

    // EIP-1967 Proxy bytecode forwarding calldata via DELEGATECALL to SLOAD(EIP1967_IMPL_SLOT).
    let mut proxy_code = vec![0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x5f, 0x36, 0x5f, 0x7f];
    proxy_code.extend_from_slice(&eip1967_impl_slot_bytes);
    proxy_code.extend_from_slice(&[
        0x54, 0x5a, 0xf4, 0x3d, 0x5f, 0x5f, 0x3e, 0x60, 54, 0x57, 0x3d, 0x5f, 0xfd, 0x5b, 0x3d,
        0x5f, 0xf3,
    ]);
    let proxy_code = Bytes::from(proxy_code);

    // ERC20 implementation bytecode: `balanceOf(address)` reading
    // `SLOAD(keccak256(pad32(user) || pad32(51))) * SLOAD(7)`.
    let mut impl_code = vec![
        0x60, 36, 0x36, 0x10, 0x15, 0x60, 11, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x60, 4, 0x35, 0x73,
    ];
    impl_code.extend_from_slice(&[0xff; 20]);
    impl_code.extend_from_slice(&[
        0x16, 0x5f, 0x52, 0x60, 51, 0x60, 0x20, 0x52, 0x60, 0x40, 0x5f, 0x20, 0x54, 0x60, 7, 0x54,
        0x02, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ]);
    let impl_code = Bytes::from(impl_code);

    let proxy_addr = Address::repeat_byte(0x70);
    let impl_addr = Address::repeat_byte(0x80);
    let alice = Address::repeat_byte(0x11);
    let user = |i: usize| Address::from_slice(&keccak256((10_000 + i as u64).to_be_bytes())[..20]);
    let balance_slot = |u: Address| -> H256 {
        let mut pre = [0u8; 64];
        pre[12..32].copy_from_slice(u.as_slice());
        pre[32..64].copy_from_slice(&U256::from(51).to_be_bytes::<32>());
        keccak256(pre)
    };

    let mut diff1 = BlockStorageDiff::default();
    diff1.new_codes.push(NewCode {
        code_hash: keccak256(&proxy_code),
        code: proxy_code.clone(),
    });
    diff1.new_codes.push(NewCode {
        code_hash: keccak256(&impl_code),
        code: impl_code.clone(),
    });
    diff1.new_accounts.push(NewAccount {
        address: keccak256(alice.as_slice()),
        balance: U256::from(ONE_ETH),
        nonce: 0,
        code_hash: H256::ZERO,
    });
    diff1.new_accounts.push(NewAccount {
        address: keccak256(proxy_addr.as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: keccak256(&proxy_code),
    });
    diff1.new_accounts.push(NewAccount {
        address: keccak256(impl_addr.as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: keccak256(&impl_code),
    });

    let mut impl_word = [0u8; 32];
    impl_word[12..32].copy_from_slice(impl_addr.as_slice());
    let mut proxy_slots = vec![
        IndexValuePair {
            index: keccak256(eip1967_impl_slot.to_be_bytes::<32>()),
            value: U256::from_be_bytes(impl_word),
        },
        IndexValuePair {
            index: keccak256(U256::from(7).to_be_bytes::<32>()),
            value: U256::from(3u64), // multiplier = 3
        },
    ];
    for i in 0..40usize {
        proxy_slots.push(IndexValuePair {
            index: keccak256(balance_slot(user(i)).as_slice()),
            value: U256::from((i as u64 + 1) * 100),
        });
    }
    diff1.storage_diffs.push(AccountStorageDiff {
        address: keccak256(proxy_addr.as_slice()),
        diffs: proxy_slots,
    });

    let db = MultiStorage::open(&db_path, 32, true, true, false).unwrap();
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(block_info(1, h(0xa1), H256::ZERO), diff1)
    .unwrap();
    if let MultiStorage::RocksDBArchive(ref arch) = db {
        arch.flush().unwrap();
    }

    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, false)).unwrap());
    tree.update_block(block_info(2, h(0xa2), h(0xa1)), BlockStorageDiff::default())
        .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::AMSTERDAM);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 1;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let addr = "127.0.0.1:18559";
    let handle = ApiBuilder::new(tree, MultiChainCfgEnv::Mainnet(cfg))
        .build_and_run(
            addr,
            100,
            Duration::from_secs(10),
            false,
            false,
            "e2e-v4-proxy".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    let make_balance_call = |u: Address| {
        let mut data = vec![0x70, 0xa0, 0x82, 0x31];
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(u.as_slice());
        CallRequest {
            inner: TransactionRequest::default()
                .from(alice)
                .to(proxy_addr)
                .input(TransactionInput::new(Bytes::from(data))),
            other: Default::default(),
        }
    };
    let batch1: Vec<CallRequest> = (0..20).map(|i| make_balance_call(user(i))).collect();
    let batch2: Vec<CallRequest> = (20..40).map(|i| make_balance_call(user(i))).collect();
    // Historical height 1 hits Archive Schema v4 directly (below StateTree diff layer 2).
    let hist_ctx = Some(DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(1)),
        block_type: BlockType::Equals,
    });

    // `batch1` exercises first-touch mid-batch learning; `batch2` exercises
    // pre-execution proxy + mapping + verified fixed-slot prefetch. Compare
    // against `eth_call` (which never runs `prefetch_multi_call`).
    let full1 = DebankApiClient::contract_multi_call(
        &client,
        batch1.clone(),
        hist_ctx.clone(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let full2 = DebankApiClient::contract_multi_call(
        &client,
        batch2.clone(),
        hist_ctx.clone(),
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let hist_id = BlockId::Number(BlockNumberOrTag::Number(1));
    for i in 0..20usize {
        let expected_1 = U256::from((i as u64 + 1) * 100 * 3);
        let expected_2 = U256::from(((20 + i) as u64 + 1) * 100 * 3);
        assert_eq!(
            full1.results[i].result,
            Bytes::from(expected_1.to_be_bytes::<32>().to_vec())
        );
        assert_eq!(
            full2.results[i].result,
            Bytes::from(expected_2.to_be_bytes::<32>().to_vec())
        );
    }
    let scalar_ref = EthApiClient::call(&client, batch2[0].clone(), hist_id, None, None)
        .await
        .unwrap();
    assert_eq!(full2.results[0].result, scalar_ref);

    // Verify `stateDiff` override and full `state` override are never clobbered by slot prefetch.
    let mut diff_map = alloy::primitives::map::B256HashMap::default();
    diff_map.insert(balance_slot(user(20)), U256::from(777u64).into());
    let mut state_ov = StateOverride::default();
    state_ov.insert(
        proxy_addr,
        AccountOverride {
            state_diff: Some(diff_map),
            ..Default::default()
        },
    );
    let ov_full = DebankApiClient::contract_multi_call(
        &client,
        batch2.clone(),
        hist_ctx.clone(),
        None,
        Some(state_ov.clone()),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let ov_scalar = EthApiClient::call(&client, batch2[0].clone(), hist_id, Some(state_ov), None)
        .await
        .unwrap();
    assert_eq!(
        ov_full.results[0].result,
        Bytes::from(U256::from(777u64 * 3).to_be_bytes::<32>().to_vec())
    );
    assert_eq!(ov_full.results[0].result, ov_scalar);

    // Full `state` clear override (`AccountState::StorageCleared`): unpopulated
    // slots must read as zero rather than leaking prefetched on-disk slots.
    let mut cleared_map = alloy::primitives::map::B256HashMap::default();
    cleared_map.insert(
        H256::from(eip1967_impl_slot_bytes),
        U256::from_be_bytes(impl_word).into(),
    );
    cleared_map.insert(
        H256::from(U256::from(7).to_be_bytes::<32>()),
        U256::from(5u64).into(),
    );
    cleared_map.insert(balance_slot(user(20)), U256::from(10u64).into());
    let mut full_clear_ov = StateOverride::default();
    full_clear_ov.insert(
        proxy_addr,
        AccountOverride {
            state: Some(cleared_map),
            ..Default::default()
        },
    );
    let cleared_res = DebankApiClient::contract_multi_call(
        &client,
        batch2,
        hist_ctx,
        None,
        Some(full_clear_ov),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        cleared_res.results[0].result,
        Bytes::from(U256::from(50u64).to_be_bytes::<32>().to_vec())
    );
    assert_eq!(
        cleared_res.results[1].result,
        Bytes::from(U256::ZERO.to_be_bytes::<32>().to_vec()),
        "cleared state leaked on-disk balance slot"
    );

    handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}
