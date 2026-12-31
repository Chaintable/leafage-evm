//! Full dual-engine (`revm::ApiBuilder` vs `evm2::ApiBuilder`) JSON-RPC parity suite
//! for Arbitrum Nitro (including ArbOS 61 MultiGas, `ArbOwner` mid-simulation state
//! mutations, `NodeInterface`, unpriced-then-priced `Evm` reuse) and Arbitrum Classic.

use alloy::primitives::keccak256;
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy::sol_types::SolCall;
use jsonrpsee::http_client::HttpClientBuilder;
use leafage_evm_chains::arbitrum::{
    arbos_state::ARBOS_STATE_ADDRESS,
    precompile::{
        ARB_GAS_INFO_ADDRESS, ARB_OWNER_ADDRESS, ARB_SYS_ADDRESS, NODE_INTERFACE_ADDRESS,
    },
    ArbitrumEvmConfig, ArbitrumExecutionMode, ArbitrumHardfork,
};
use leafage_evm_rpc::{ApiBuilder, DebankApiClient, EthApiClient, MultiChainCfgEnv, PreApiClient};
use leafage_evm_storage::{
    Evm2State, EvmStorageWrite, MultiStorage, RevmState, StateDBProvider, StateDBWrapper,
    StateTree, StateTreeConfig, StateTypes,
};
use leafage_evm_types::{
    AccountStorageDiff, Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff,
    Bytes, CallRequest, CfgEnv, DebankBlockContext, IndexValuePair, NewAccount, NewCode, H256,
    U256,
};
use std::sync::Arc;
use std::time::Duration;

alloy::sol! {
    function arbBlockNumber() external view returns (uint256);
    function arbChainID() external view returns (uint256);
    function arbOSVersion() external view returns (uint256);
    function isTopLevelCall() external view returns (bool);
    function setMinimumL2BaseFee(uint256 priceInWei) external;
    function getMinimumGasPrice() external view returns (uint256);
    function gasEstimateComponents(address to, bool contractCreation, bytes data)
        external
        payable
        returns (uint64 gasEstimate, uint64 gasEstimateForL1, uint256 baseFee, uint256 l1BaseFeeEstimate);
    function gasEstimateL1Component(address to, bool contractCreation, bytes data)
        external
        payable
        returns (uint64 gasEstimateForL1, uint256 baseFee, uint256 l1BaseFeeEstimate);
    function blockL1Num(uint64 l2BlockNum) external view returns (uint64 l1BlockNum);
    function l2BlockRangeForL1(uint64 blockNum) external view returns (uint64 firstBlock, uint64 lastBlock);
}

fn arbos_slot_at(storage_key: &[u8], offset: u64) -> U256 {
    let key = U256::from(offset).to_be_bytes::<32>();
    let mut input = Vec::with_capacity(storage_key.len() + 31);
    input.extend_from_slice(storage_key);
    input.extend_from_slice(&key[..31]);
    let hashed = keccak256(input);
    let mut slot = [0u8; 32];
    slot[..31].copy_from_slice(&hashed[..31]);
    slot[31] = key[31];
    U256::from_be_bytes(slot)
}

fn arbos_subspace(parent: &[u8], id: u8) -> Vec<u8> {
    let mut buf = Vec::with_capacity(parent.len() + 1);
    buf.extend_from_slice(parent);
    buf.push(id);
    keccak256(buf).to_vec()
}

fn arbos_addr_set_slot(set_key: &[u8], member: Address) -> U256 {
    // AddressSet layout: offset 0 = size, mapped index at keccak(set_key || padded_addr), array at offset 1..
    let by_addr_sub = arbos_subspace(set_key, 0);
    let mut word = [0u8; 32];
    word[12..32].copy_from_slice(member.as_slice());
    let mut input = Vec::with_capacity(by_addr_sub.len() + 31);
    input.extend_from_slice(&by_addr_sub);
    input.extend_from_slice(&word[..31]);
    let hashed = keccak256(input);
    let mut slot = [0u8; 32];
    slot[..31].copy_from_slice(&hashed[..31]);
    slot[31] = word[31];
    U256::from_be_bytes(slot)
}

fn storage_index(slot: U256) -> H256 {
    keccak256(slot.to_be_bytes::<32>())
}

fn normalized_rpc_value<T: serde::Serialize>(resp: &T) -> serde_json::Value {
    let mut val = serde_json::to_value(resp).unwrap();
    let mut map = std::collections::HashMap::<String, String>::new();
    fn visit(v: &mut serde_json::Value, map: &mut std::collections::HashMap<String, String>) {
        match v {
            serde_json::Value::Object(obj) => {
                // Strip wall-clock duration fields (`timeCost` / `time_cost`).
                obj.remove("timeCost");
                obj.remove("time_cost");
                for key in [
                    "id",
                    "parent_trace_id",
                    "trace_id",
                    "tx_id",
                    "transactionHash",
                ] {
                    if let Some(serde_json::Value::String(s)) = obj.get_mut(key) {
                        if !s.is_empty() {
                            let next = format!("id_{}", map.len());
                            let mapped = map.entry(s.clone()).or_insert(next).clone();
                            *s = mapped;
                        }
                    }
                }
                for child in obj.values_mut() {
                    visit(child, map);
                }
            }
            serde_json::Value::Array(arr) => {
                for child in arr {
                    visit(child, map);
                }
            }
            _ => {}
        }
    }
    visit(&mut val, &mut map);
    val
}

fn nitro_block_info(
    number: u64,
    hash: H256,
    parent_hash: H256,
    l1_num: u64,
    arbos_version: u64,
    base_fee: u64,
) -> BlockInfo {
    let mut info = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    info.inner.header.hash = hash;
    info.inner.header.inner.number = number;
    info.inner.header.inner.parent_hash = parent_hash;
    info.inner.header.inner.gas_limit = 32_000_000;
    info.inner.header.inner.base_fee_per_gas = Some(base_fee);
    info.inner.header.inner.difficulty = U256::ONE;
    info.inner.header.inner.extra_data = Bytes::from(vec![0; 32]);
    let mut mix_hash = [0u8; 32];
    mix_hash[8..16].copy_from_slice(&l1_num.to_be_bytes());
    mix_hash[16..24].copy_from_slice(&arbos_version.to_be_bytes());
    info.inner.header.inner.mix_hash = H256::from(mix_hash);
    info
}

#[tokio::test(flavor = "multi_thread")]
async fn arbitrum_nitro_arbos61_all_rpc_methods_match_revm() {
    let db_path = std::env::temp_dir().join(format!(
        "leafage-arb-evm2-parity-nitro-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();

    let owner = Address::repeat_byte(0x11);
    let user = Address::repeat_byte(0x12);
    let counter = Address::repeat_byte(0x21);
    let probe = Address::repeat_byte(0x22);

    // Counter + Keccak + Subcall to probe + Log1:
    // SLOAD(0) + 1 -> SSTORE(0); KECCAK256(0, 32); STATICCALL(probe); LOG1; RETURN(slot0 || gasprice)
    let mut counter_vec = vec![
        0x5f, 0x54, // PUSH0; SLOAD
        0x60, 0x01, 0x01, // PUSH1 1; ADD
        0x80, 0x5f, 0x55, // DUP1; PUSH0; SSTORE
        0x5f, 0x52, // PUSH0; MSTORE (mem[0..32] = new counter)
        0x60, 0x20, 0x5f, 0x20, 0x50, // KECCAK256(0, 32); POP
        0x3a, 0x60, 0x20, 0x52, // GASPRICE; PUSH1 32; MSTORE (mem[32..64] = gasprice)
        // STATICCALL probe -> mem[64..96]
        0x60, 0x20, 0x60, 0x40, 0x5f, 0x5f, 0x73,
    ];
    counter_vec.extend_from_slice(probe.as_slice());
    counter_vec.extend_from_slice(&[
        0x5a, 0xfa, 0x50, // GAS; STATICCALL; POP
        // LOG1(offset=0, size=32, topic0=0x77)
        0x60, 0x77, 0x60, 0x20, 0x5f, 0xa1, // RETURN mem[0..96]
        0x60, 0x60, 0x5f, 0xf3,
    ]);
    let counter_code = Bytes::from(counter_vec);
    let counter_hash = keccak256(&counter_code);

    // Probe contract: calls `ArbSys.isTopLevelCall()` (must return `false` inside subcall!)
    // and returns `BLOCKHASH(0) ^ isTopLevelCall`
    let mut probe_vec = vec![
        0x63, 0x25, 0x13, 0x8b,
        0x8c, // selector isTopLevelCall() = 0xd5138b8c -> wait: use SolCall!
    ];
    probe_vec.clear();
    let sel = isTopLevelCallCall::SELECTOR;
    probe_vec.extend_from_slice(&[
        0x63, sel[0], sel[1], sel[2], sel[3], 0x60, 0xe0, 0x1b, 0x5f,
        0x52, // store selector at 0
        0x60, 0x20, 0x5f, 0x60, 0x04, 0x5f, 0x73,
    ]);
    probe_vec.extend_from_slice(ARB_SYS_ADDRESS.as_slice());
    probe_vec.extend_from_slice(&[
        0x5a, 0xfa, 0x50, // STATICCALL ArbSys.isTopLevelCall()
        0x60, 0x20, 0x5f, 0xf3, // RETURN mem[0..32]
    ]);
    let probe_code = Bytes::from(probe_vec);
    let probe_hash = keccak256(&probe_code);

    let l1_sub = arbos_subspace(&[], 0);
    let l2_sub = arbos_subspace(&[], 1);
    let owners_set = arbos_subspace(&[], 4);

    let genesis = nitro_block_info(
        0,
        H256::repeat_byte(0xa0),
        H256::ZERO,
        19_000_000,
        61,
        100_000_000,
    );
    let genesis_diff = BlockStorageDiff {
        new_accounts: vec![
            NewAccount {
                address: keccak256(owner),
                balance: U256::from(10_000_000_000_000_000_000u128),
                nonce: 0,
                code_hash: H256::ZERO,
            },
            NewAccount {
                address: keccak256(user),
                balance: U256::from(10_000_000_000_000_000_000u128),
                nonce: 0,
                code_hash: H256::ZERO,
            },
            NewAccount {
                address: keccak256(ARBOS_STATE_ADDRESS),
                balance: U256::ZERO,
                nonce: 1,
                code_hash: H256::ZERO,
            },
            NewAccount {
                address: keccak256(counter),
                balance: U256::ZERO,
                nonce: 1,
                code_hash: counter_hash,
            },
            NewAccount {
                address: keccak256(probe),
                balance: U256::ZERO,
                nonce: 1,
                code_hash: probe_hash,
            },
        ],
        storage_diffs: vec![
            AccountStorageDiff {
                address: keccak256(ARBOS_STATE_ADDRESS),
                diffs: vec![
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&[], 0)),
                        value: U256::from(61u64), // ArbOS 61 (MultiGas + ArbOS 61 discount)
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&[], 7)),
                        value: U256::from(1u64), // brotli_level = 1
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&l1_sub, 7)),
                        value: U256::from(250_000_000u64), // L1 price_per_unit
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&l2_sub, 1)),
                        value: U256::from(32_000_000u64), // per_block_gas_limit
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&l2_sub, 2)),
                        value: U256::from(100_000_000u64), // base_fee_wei
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&l2_sub, 3)),
                        value: U256::from(100_000_000u64), // min_base_fee_wei
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&l2_sub, 7)),
                        value: U256::from(32_000_000u64), // tx_gas_limit
                    },
                    // Seed `owner` in ChainOwners AddressSet (`subspace 4`):
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&owners_set, 0)),
                        value: U256::ONE,
                    },
                    IndexValuePair {
                        index: storage_index(arbos_slot_at(&owners_set, 1)),
                        value: U256::from_be_slice(owner.into_word().as_slice()),
                    },
                    IndexValuePair {
                        index: storage_index(arbos_addr_set_slot(&owners_set, owner)),
                        value: U256::ONE,
                    },
                ],
            },
            AccountStorageDiff {
                address: keccak256(counter),
                diffs: vec![IndexValuePair {
                    index: storage_index(U256::ZERO),
                    value: U256::from(10u64),
                }],
            },
        ],
        new_codes: vec![
            NewCode {
                code_hash: counter_hash,
                code: counter_code,
            },
            NewCode {
                code_hash: probe_hash,
                code: probe_code,
            },
        ],
        ..Default::default()
    };
    let build_db = |suffix: &str| {
        let path = db_path.join(suffix);
        std::fs::create_dir_all(&path).unwrap();
        let db = MultiStorage::open(&path, 64, false, false, false).unwrap();
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(genesis.clone(), genesis_diff.clone())
        .unwrap();
        db
    };
    fn make_nitro_tree<T: StateTypes>(db: MultiStorage) -> Arc<StateTree<MultiStorage, T>> {
        let tree = Arc::new(
            StateTree::<_, T>::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap(),
        );
        tree.update_block(
            nitro_block_info(
                1,
                H256::repeat_byte(0xb1),
                H256::repeat_byte(0xa0),
                19_000_001,
                61,
                100_000_000,
            ),
            BlockStorageDiff::default(),
        )
        .unwrap();
        tree
    }
    let revm_tree = make_nitro_tree::<RevmState>(build_db("revm"));
    let evm2_tree = make_nitro_tree::<Evm2State>(build_db("evm2"));

    let mut cfg = CfgEnv::new_with_spec(ArbitrumHardfork::Osaka);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 42161;
    let arb_custom = ArbitrumEvmConfig {
        genesis_block_num: Some(0),
        ..Default::default()
    };
    let revm_multi = MultiChainCfgEnv::Arbitrum((cfg, Some(arb_custom)));
    let evm2_multi = leafage_evm_rpc::evm2::MultiChainCfgEnv::try_from(revm_multi.clone()).unwrap();

    let revm_handle = ApiBuilder::new(revm_tree, revm_multi)
        .with_multicall_parallelism(2)
        .build_and_run(
            "127.0.0.1:18581",
            100,
            Duration::from_secs(10),
            false,
            false,
            "arb-parity-revm".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
    let evm2_handle = leafage_evm_rpc::evm2::ApiBuilder::new(evm2_tree, evm2_multi)
        .with_multicall_parallelism(2)
        .build_and_run(
            "127.0.0.1:18582",
            100,
            Duration::from_secs(10),
            false,
            false,
            "arb-parity-evm2".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();

    let revm_client = HttpClientBuilder::default()
        .build("http://127.0.0.1:18581")
        .unwrap();
    let evm2_client = HttpClientBuilder::default()
        .build("http://127.0.0.1:18582")
        .unwrap();
    let latest = BlockId::Number(BlockNumberOrTag::Latest);
    let ctx = Some(DebankBlockContext {
        block_id: latest,
        block_type: leafage_evm_types::BlockType::Equals,
    });

    let req = |from: Address, to: Address, data: Vec<u8>| CallRequest {
        inner: TransactionRequest::default()
            .from(from)
            .to(to)
            .input(TransactionInput::new(Bytes::from(data))),
        other: Default::default(),
    };

    let mut unpriced_counter = req(user, counter, vec![0x11; 64]);
    unpriced_counter.inner = unpriced_counter.inner.gas_price(0);
    let mut priced_counter = req(user, counter, vec![0x22; 64]);
    priced_counter.inner = priced_counter.inner.gas_price(250_000_000);

    let batch = vec![
        req(user, ARB_SYS_ADDRESS, arbBlockNumberCall {}.abi_encode()),
        req(user, ARB_SYS_ADDRESS, arbChainIDCall {}.abi_encode()),
        req(user, ARB_SYS_ADDRESS, arbOSVersionCall {}.abi_encode()),
        req(user, ARB_SYS_ADDRESS, isTopLevelCallCall {}.abi_encode()),
        unpriced_counter.clone(),
        priced_counter.clone(),
        req(user, counter, vec![0x33; 128]),
        req(
            user,
            NODE_INTERFACE_ADDRESS,
            gasEstimateComponentsCall {
                to: counter,
                contractCreation: false,
                data: Bytes::from_static(&[1, 2, 3, 4]),
            }
            .abi_encode(),
        ),
        req(
            user,
            NODE_INTERFACE_ADDRESS,
            gasEstimateL1ComponentCall {
                to: counter,
                contractCreation: false,
                data: Bytes::from_static(&[1, 2, 3, 4]),
            }
            .abi_encode(),
        ),
        req(
            user,
            NODE_INTERFACE_ADDRESS,
            blockL1NumCall { l2BlockNum: 1 }.abi_encode(),
        ),
        req(
            user,
            NODE_INTERFACE_ADDRESS,
            l2BlockRangeForL1Call {
                blockNum: 19_000_001,
            }
            .abi_encode(),
        ),
    ];

    // 1. `eth_call` 1:1 parity across every call in `batch`
    for (i, c) in batch.iter().enumerate() {
        let r1 = EthApiClient::call(&revm_client, c.clone(), latest, None, None)
            .await
            .unwrap();
        let r2 = EthApiClient::call(&evm2_client, c.clone(), latest, None, None)
            .await
            .unwrap();
        assert_eq!(r1, r2, "eth_call mismatch at case {i}");
    }

    // 2. `eth_multiCall` serial & parallel 1:1 parity
    for parallel in [false, true] {
        let m1 = EthApiClient::multi_call(
            &revm_client,
            batch.clone(),
            latest,
            Some(false),
            Some(parallel),
            Some(false),
        )
        .await
        .unwrap();
        let m2 = EthApiClient::multi_call(
            &evm2_client,
            batch.clone(),
            latest,
            Some(false),
            Some(parallel),
            Some(false),
        )
        .await
        .unwrap();
        assert_eq!(
            normalized_rpc_value(&m1),
            normalized_rpc_value(&m2),
            "eth_multiCall mismatch (parallel={parallel})"
        );
    }

    // 3. `debank_contractMultiCall` serial & parallel 1:1 parity
    for parallel in [false, true] {
        let m1 = DebankApiClient::contract_multi_call(
            &revm_client,
            batch.clone(),
            ctx.clone(),
            None,
            None,
            Some(false),
            Some(parallel),
            Some(false),
        )
        .await
        .unwrap();
        let m2 = DebankApiClient::contract_multi_call(
            &evm2_client,
            batch.clone(),
            ctx.clone(),
            None,
            None,
            Some(false),
            Some(parallel),
            Some(false),
        )
        .await
        .unwrap();
        assert!(m1.stats.success);
        assert_eq!(
            normalized_rpc_value(&m1),
            normalized_rpc_value(&m2),
            "contractMultiCall mismatch (parallel={parallel})"
        );
    }

    // 4. `estimateGas` 1:1 parity across ArbOS 61 MultiGas + L1 brotli poster gas
    for (i, c) in [&unpriced_counter, &priced_counter, &batch[6], &batch[0]]
        .into_iter()
        .enumerate()
    {
        let g1 = DebankApiClient::estimate_gas(&revm_client, c.clone(), ctx.clone(), None)
            .await
            .unwrap();
        let g2 = DebankApiClient::estimate_gas(&evm2_client, c.clone(), ctx.clone(), None)
            .await
            .unwrap();
        assert_eq!(g1, g2, "estimateGas mismatch at case {i}");
    }

    // 5. `simulateTransactions` stateful cross-call sequence:
    //    - tx 0: ArbOS 61 MultiGas counter (0->non-zero / non-zero->non-zero + subcall + log)
    //    - tx 1: unpriced counter call (lowers basefee inside tx 1)
    //    - tx 2: priced counter call (must see restored basefee = 100_000_000!)
    //    - tx 3: `ArbOwner.setMinimumL2BaseFee(777_000_000)` mid-simulation ArbOS mutation
    //    - tx 4: `ArbGasInfo.getMinimumGasPrice()` (must observe 777_000_000!)
    let sim_txs = vec![
        batch[6].clone(),
        unpriced_counter.clone(),
        priced_counter.clone(),
        req(
            owner,
            ARB_OWNER_ADDRESS,
            setMinimumL2BaseFeeCall {
                priceInWei: U256::from(777_000_000u64),
            }
            .abi_encode(),
        ),
        req(
            user,
            ARB_GAS_INFO_ADDRESS,
            getMinimumGasPriceCall {}.abi_encode(),
        ),
    ];
    let sim1 =
        DebankApiClient::simulate_transactions(&revm_client, sim_txs.clone(), ctx.clone(), None)
            .await
            .unwrap();
    let sim2 =
        DebankApiClient::simulate_transactions(&evm2_client, sim_txs.clone(), ctx.clone(), None)
            .await
            .unwrap();
    assert!(sim1.stats.success);
    assert_eq!(
        U256::from_be_slice(&sim2.results[4].traces[0].output),
        U256::from(777_000_000u64)
    );
    assert_eq!(
        normalized_rpc_value(&sim1),
        normalized_rpc_value(&sim2),
        "simulateTransactions stateful sequence parity"
    );

    // 6. `pre_traceCall` & `pre_traceMany` 1:1 parity
    let trace1 = PreApiClient::trace_call(&revm_client, batch[6].clone(), Some(latest))
        .await
        .unwrap();
    let trace2 = PreApiClient::trace_call(&evm2_client, batch[6].clone(), Some(latest))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&trace1).unwrap(),
        serde_json::to_value(&trace2).unwrap(),
        "pre_traceCall parity"
    );

    let many1 = PreApiClient::trace_many(&revm_client, sim_txs.clone(), Some(latest))
        .await
        .unwrap();
    let many2 = PreApiClient::trace_many(&evm2_client, sim_txs, Some(latest))
        .await
        .unwrap();
    assert_eq!(
        normalized_rpc_value(&many1),
        normalized_rpc_value(&many2),
        "pre_traceMany parity"
    );

    revm_handle.stop().unwrap();
    evm2_handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}

#[tokio::test(flavor = "multi_thread")]
async fn arbitrum_classic_all_rpc_methods_match_revm() {
    let db_path = std::env::temp_dir().join(format!(
        "leafage-arb-evm2-parity-classic-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();

    let user = Address::repeat_byte(0x11);
    let classic_probe = Address::repeat_byte(0x31);
    let bad_delegate = Address::repeat_byte(0x32);

    // Classic probe: MLOAD(64) must NOT expand Classic write-only MSIZE (remains 0 -> mem[0..32] == 0);
    // after MSTORE(0, ...), MSIZE becomes 32 -> mem[32..64] == 32;
    // RETURNDATACOPY(dst=64, src=16, len=32) before any CALL ignores non-zero src offset (zeroes);
    // RETURN(0, 96).
    let classic_code = Bytes::from_static(&[
        0x60, 0x40, 0x51, 0x50, // PUSH1 64; MLOAD; POP
        0x59, 0x60, 0x00, 0x52, // MSIZE (== 0); PUSH1 0; MSTORE
        0x59, 0x60, 0x20, 0x52, // MSIZE (== 32); PUSH1 32; MSTORE
        0x60, 0x20, 0x60, 0x10, 0x60, 0x40, 0x3e, // RETURNDATACOPY(64, 16, 32)
        0x60, 0x60, 0x60, 0x00, 0xf3, // RETURN(0, 96)
    ]);
    let classic_hash = keccak256(&classic_code);

    // Reserved Classic DELEGATECALL (`0xf4`) must halt identically on both engines.
    let delegate_code = Bytes::from_static(&[
        0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x5a, 0xf4, 0x00,
    ]);
    let delegate_hash = keccak256(&delegate_code);

    let mut b0 = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    b0.inner.header.hash = H256::repeat_byte(0xc0);
    b0.inner.header.inner.number = 10_000_000;
    b0.inner.header.inner.gas_limit = 32_000_000;
    b0.other
        .insert("l1BlockNumber".to_string(), serde_json::json!("0xd00000"));

    let diff = BlockStorageDiff {
        new_accounts: vec![
            NewAccount {
                address: keccak256(user),
                balance: U256::from(10_000_000_000_000_000_000u128),
                nonce: 0,
                code_hash: H256::ZERO,
            },
            NewAccount {
                address: keccak256(classic_probe),
                balance: U256::ZERO,
                nonce: 1,
                code_hash: classic_hash,
            },
            NewAccount {
                address: keccak256(bad_delegate),
                balance: U256::ZERO,
                nonce: 1,
                code_hash: delegate_hash,
            },
        ],
        new_codes: vec![
            NewCode {
                code_hash: classic_hash,
                code: classic_code,
            },
            NewCode {
                code_hash: delegate_hash,
                code: delegate_code,
            },
        ],
        ..Default::default()
    };
    let build_classic_db = |suffix: &str| {
        let path = db_path.join(suffix);
        std::fs::create_dir_all(&path).unwrap();
        let db = MultiStorage::open(&path, 64, false, false, false).unwrap();
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(b0.clone(), diff.clone())
        .unwrap();
        db
    };
    fn make_classic_tree<T: StateTypes>(db: MultiStorage) -> Arc<StateTree<MultiStorage, T>> {
        let tree = Arc::new(
            StateTree::<_, T>::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap(),
        );
        let mut b1 = BlockInfo {
            inner: Block::empty(Default::default()),
            other: Default::default(),
        };
        b1.inner.header.hash = H256::repeat_byte(0xc1);
        b1.inner.header.inner.parent_hash = H256::repeat_byte(0xc0);
        b1.inner.header.inner.number = 10_000_001;
        b1.inner.header.inner.gas_limit = 32_000_000;
        b1.other
            .insert("l1BlockNumber".to_string(), serde_json::json!("0xd00001"));
        tree.update_block(b1, BlockStorageDiff::default()).unwrap();
        tree
    }
    let revm_tree = make_classic_tree::<RevmState>(build_classic_db("revm"));
    let evm2_tree = make_classic_tree::<Evm2State>(build_classic_db("evm2"));

    let mut cfg = CfgEnv::new_with_spec(ArbitrumHardfork::Berlin);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 42161;
    let classic_custom = ArbitrumEvmConfig {
        execution_mode: ArbitrumExecutionMode::Classic,
        ..Default::default()
    };
    let revm_multi = MultiChainCfgEnv::Arbitrum((cfg, Some(classic_custom)));
    let evm2_multi = leafage_evm_rpc::evm2::MultiChainCfgEnv::try_from(revm_multi.clone()).unwrap();

    let revm_handle = ApiBuilder::new(revm_tree, revm_multi)
        .build_and_run(
            "127.0.0.1:18583",
            100,
            Duration::from_secs(10),
            false,
            false,
            "arb-classic-revm".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
    let evm2_handle = leafage_evm_rpc::evm2::ApiBuilder::new(evm2_tree, evm2_multi)
        .build_and_run(
            "127.0.0.1:18584",
            100,
            Duration::from_secs(10),
            false,
            false,
            "arb-classic-evm2".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();

    let revm_client = HttpClientBuilder::default()
        .build("http://127.0.0.1:18583")
        .unwrap();
    let evm2_client = HttpClientBuilder::default()
        .build("http://127.0.0.1:18584")
        .unwrap();
    let latest = BlockId::Number(BlockNumberOrTag::Latest);

    let reqs = vec![
        CallRequest {
            inner: TransactionRequest::default().from(user).to(classic_probe),
            other: Default::default(),
        },
        CallRequest {
            inner: TransactionRequest::default()
                .from(user)
                .to(ARB_SYS_ADDRESS)
                .input(TransactionInput::new(Bytes::from(
                    arbBlockNumberCall {}.abi_encode(),
                ))),
            other: Default::default(),
        },
        CallRequest {
            inner: TransactionRequest::default().from(user).to(bad_delegate),
            other: Default::default(),
        },
    ];

    let mc1 = DebankApiClient::contract_multi_call(
        &revm_client,
        reqs.clone(),
        None,
        None,
        None,
        Some(false),
        Some(false),
        Some(false),
    )
    .await
    .unwrap();
    let mc2 = DebankApiClient::contract_multi_call(
        &evm2_client,
        reqs.clone(),
        None,
        None,
        None,
        Some(false),
        Some(false),
        Some(false),
    )
    .await
    .unwrap();
    assert_eq!(
        U256::from_be_slice(&mc2.results[0].result[..32]),
        U256::ZERO
    );
    assert_eq!(
        U256::from_be_slice(&mc2.results[0].result[32..64]),
        U256::from(32u64)
    );
    assert_eq!(
        normalized_rpc_value(&mc1),
        normalized_rpc_value(&mc2),
        "Classic contractMultiCall parity"
    );

    let sim1 = DebankApiClient::simulate_transactions(&revm_client, reqs.clone(), None, None)
        .await
        .unwrap();
    let sim2 = DebankApiClient::simulate_transactions(&evm2_client, reqs.clone(), None, None)
        .await
        .unwrap();
    assert_eq!(
        normalized_rpc_value(&sim1),
        normalized_rpc_value(&sim2),
        "Classic simulateTransactions parity"
    );

    let tr1 = PreApiClient::trace_many(&revm_client, reqs.clone(), Some(latest))
        .await
        .unwrap();
    let tr2 = PreApiClient::trace_many(&evm2_client, reqs, Some(latest))
        .await
        .unwrap();
    assert_eq!(
        normalized_rpc_value(&tr1),
        normalized_rpc_value(&tr2),
        "Classic pre_traceMany parity"
    );

    revm_handle.stop().unwrap();
    evm2_handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}
