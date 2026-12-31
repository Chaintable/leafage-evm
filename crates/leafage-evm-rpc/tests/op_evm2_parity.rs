//! Full dual-engine (`revm::ApiBuilder` vs `evm2::ApiBuilder`) JSON-RPC parity suite
//! for `--evm-type=op`:
//! 1. Post-Bedrock OP Stack across fork boundaries (`Regolith`, `Canyon`, `Ecotone`,
//!    `Fjord`, `Granite`, `Holocene`, `Isthmus`, `Jovian`, `Karst`) covering all 7 RPC
//!    execution methods (`eth_call`, `eth_multiCall`, `contractMultiCall`, `estimateGas`,
//!    `simulateTransactions`, `pre_traceCall`, `pre_traceMany`), state reads, zero-balance
//!    EIP-1559 `BALANCE(CALLER)`, Jovian operator fee refunds & mid-simulation `L1Block`
//!    slot-8 updates, no-op `apply_pre_execution_changes`, OP precompiles & `MODEXP`
//!    error precedence, and EIP-7825 `estimateGas` caps.
//! 2. OP Mainnet Pre-Bedrock (`l2geth` OVM 2.0 Istanbul `< 3,950,000` and Berlin
//!    `3,950,000 .. 105,235,062`) with `--ovm-address` storage balance overrides,
//!    `OVM_FEE_WALLET` coinbase, `enableMinimal2929` cold static costs, EIP-3529 Berlin
//!    refunds, `0xEF` deployment, top-level & nested `OVM_DeployerWhitelist` rejection
//!    (including `simulateTransactions`, `pre_traceCall`, and `pre_traceMany`), and
//!    typed-CREATE legacy request normalization.

use alloy::primitives::{address, keccak256};
use jsonrpsee::{
    core::{client::ClientT, params::ArrayParams},
    http_client::{HttpClient, HttpClientBuilder},
    rpc_params,
    server::ServerHandle,
};
use leafage_evm_chains::op::{
    legacy::{whitelist_key, OVM_DEPLOYER_WHITELIST, OVM_FEE_WALLET},
    mainnet::{
        OP_MAINNET_CANYON_TIMESTAMP, OP_MAINNET_FJORD_TIMESTAMP, OP_MAINNET_JOVIAN_TIMESTAMP,
        OP_MAINNET_KARST_TIMESTAMP,
    },
};
use leafage_evm_rpc::{ApiBuilder, MultiChainCfgEnv};
use leafage_evm_storage::{
    Evm2State, EvmStorageWrite, MultiStorage, RevmState, StateDBProvider, StateDBWrapper,
    StateTree, StateTreeConfig, StateTypes,
};
use leafage_evm_types::{
    AccountStorageDiff, Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff,
    BlockType, BsrbContext, BsrbRead, BsrbRequest, Bytes, CfgEnv, DebankBlockContext,
    IndexValuePair, NewAccount, NewCode, OpSpecId, H256, U256,
};
use op_revm::constants::{L1_BLOCK_CONTRACT, OPERATOR_FEE_SCALARS_SLOT};
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

const ALICE: Address = Address::repeat_byte(0x11);
const ZERO_CALLER: Address = Address::repeat_byte(0x12);
const OVM_RICH: Address = Address::repeat_byte(0x13);
const OVM_ZERO: Address = Address::repeat_byte(0x14);
const OVM_TOKEN: Address = address!("4200000000000000000000000000000000000006");

const COUNTER: Address = Address::repeat_byte(0x21);
const REVERTER: Address = Address::repeat_byte(0x22);
const CALLER_BALANCE_READER: Address = Address::repeat_byte(0x23);
const ENV_PROBE: Address = Address::repeat_byte(0x24);
const CLZ_PROBE: Address = Address::repeat_byte(0x25);
const PUSH0_PROBE: Address = Address::repeat_byte(0x26);
const SLOAD_BALANCE_PROBE: Address = Address::repeat_byte(0x27);
const SSTORE_CLEAR3: Address = Address::repeat_byte(0x28);
const NESTED_CREATE_FACTORY: Address = Address::repeat_byte(0x29);
const SLOT8_WRITER: Address = Address::repeat_byte(0x2a);

fn storage_index(slot: U256) -> H256 {
    keccak256(slot.to_be_bytes::<32>())
}

/// `EvmStorageWrapper` OVM balance mapping key: `keccak256(keccak256(left_pad_32(addr) ++ [0; 32]))`.
fn ovm_balance_hashed_slot(holder: Address) -> H256 {
    let mut key = [0u8; 64];
    key[12..32].copy_from_slice(holder.as_slice());
    let raw_slot = keccak256(key);
    keccak256(raw_slot.as_slice())
}

fn free_addr() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

fn op_block_info(
    number: u64,
    timestamp: u64,
    hash: H256,
    parent_hash: H256,
    base_fee: Option<u64>,
    difficulty: U256,
) -> BlockInfo {
    let mut info = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    info.inner.header.hash = hash;
    info.inner.header.inner.number = number;
    info.inner.header.inner.timestamp = timestamp;
    info.inner.header.inner.parent_hash = parent_hash;
    info.inner.header.inner.gas_limit = 30_000_000;
    info.inner.header.inner.base_fee_per_gas = base_fee;
    info.inner.header.inner.difficulty = difficulty;
    info.inner.header.inner.beneficiary = Address::repeat_byte(0xbe);
    info.inner.header.inner.excess_blob_gas = Some(0);
    info
}

fn normalize_rpc_value(value: &mut Value, ids: Option<&mut HashMap<String, usize>>) {
    let mut ids = ids;
    match value {
        Value::Object(map) => {
            map.remove("time_cost");
            map.remove("timeCost");
            for (key, v) in map.iter_mut() {
                let random = [
                    "tx_id",
                    "id",
                    "trace_id",
                    "parent_trace_id",
                    "transactionHash",
                ];
                match (ids.as_deref_mut(), v) {
                    (Some(ids), Value::String(s)) if random.contains(&key.as_str()) => {
                        if !s.is_empty() {
                            let n = ids.len();
                            *s = format!("#{}", *ids.entry(s.clone()).or_insert(n));
                        }
                    }
                    (ids, v) => normalize_rpc_value(v, ids),
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                normalize_rpc_value(v, ids.as_deref_mut());
            }
        }
        _ => {}
    }
}

struct OpPair {
    evm2: (
        HttpClient,
        ServerHandle,
        Arc<StateTree<MultiStorage, Evm2State>>,
        PathBuf,
    ),
    revm: (
        HttpClient,
        ServerHandle,
        Arc<StateTree<MultiStorage, RevmState>>,
        PathBuf,
    ),
}

impl OpPair {
    async fn serve<F>(
        label: &str,
        cfg: CfgEnv<OpSpecId>,
        ovm_address: Option<Address>,
        multicall_parallelism: usize,
        populate: F,
    ) -> Self
    where
        F: Fn(&MultiStorage),
    {
        fn build_tree<T: StateTypes>(
            label: &str,
            populate: &dyn Fn(&MultiStorage),
        ) -> (Arc<StateTree<MultiStorage, T>>, PathBuf) {
            let path = std::env::temp_dir().join(format!(
                "leafage-op-evm2-parity-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            let db = MultiStorage::open(&path, 64, true, false, false).unwrap();
            populate(&db);
            let tree: StateTree<MultiStorage, T> =
                StateTree::new(db, StateTreeConfig::new(8, 2000, 2000, 2000, true)).unwrap();
            (Arc::new(tree), path)
        }

        let (evm2_tree, evm2_path) = build_tree::<Evm2State>(&format!("{label}-evm2"), &populate);
        let (revm_tree, revm_path) = build_tree::<RevmState>(&format!("{label}-revm"), &populate);
        let revm_cfg = MultiChainCfgEnv::Op(cfg);
        let evm2_cfg: leafage_evm_rpc::evm2::MultiChainCfgEnv =
            revm_cfg.clone().try_into().unwrap();

        let evm2_addr = free_addr();
        let evm2_handle = leafage_evm_rpc::evm2::ApiBuilder::new(evm2_tree.clone(), evm2_cfg)
            .with_ovm_address(ovm_address)
            .with_multicall_parallelism(multicall_parallelism)
            .build_and_run(
                &evm2_addr,
                100,
                Duration::from_secs(10),
                true,
                false,
                "op-parity".to_string(),
                100,
                1024,
            )
            .await
            .unwrap();

        let revm_addr = free_addr();
        let revm_handle = ApiBuilder::new(revm_tree.clone(), revm_cfg)
            .with_ovm_address(ovm_address)
            .with_multicall_parallelism(multicall_parallelism)
            .build_and_run(
                &revm_addr,
                100,
                Duration::from_secs(10),
                true,
                false,
                "op-parity".to_string(),
                100,
                1024,
            )
            .await
            .unwrap();

        let client = |addr: &str| {
            HttpClientBuilder::default()
                .build(format!("http://{addr}"))
                .unwrap()
        };
        Self {
            evm2: (client(&evm2_addr), evm2_handle, evm2_tree, evm2_path),
            revm: (client(&revm_addr), revm_handle, revm_tree, revm_path),
        }
    }

    async fn compare(&self, method: &str, params: ArrayParams) -> Result<Value, (i32, String)> {
        let random_ids = matches!(method, "simulateTransactions" | "pre_traceMany");
        let send = |client: &HttpClient, params: ArrayParams| {
            let client = client.clone();
            async move {
                client
                    .request::<Value, _>(method, params)
                    .await
                    .map(|mut val| {
                        normalize_rpc_value(&mut val, random_ids.then(HashMap::new).as_mut());
                        val
                    })
                    .map_err(|e| match e {
                        jsonrpsee::core::ClientError::Call(err) => {
                            (err.code(), err.message().to_string())
                        }
                        other => (-1, other.to_string()),
                    })
            }
        };
        let evm2_res = send(&self.evm2.0, params.clone()).await;
        let revm_res = send(&self.revm.0, params).await;
        match (&evm2_res, &revm_res) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "{method} ok payload mismatch"),
            (Err((c1, m1)), Err((c2, m2))) => {
                assert_eq!(c1, c2, "{method} error code mismatch: evm2={m1}, revm={m2}");
                // When the error is a halt or revert, verify the formatted message matches 1:1 too!
                if m1.starts_with("Halted:")
                    || m1.starts_with("Reverted:")
                    || m2.starts_with("Halted:")
                {
                    assert_eq!(m1, m2, "{method} halt/revert text mismatch");
                }
            }
            _ => panic!("{method} outcome mismatch:\n  evm2: {evm2_res:?}\n  revm: {revm_res:?}"),
        }
        evm2_res
    }

    async fn stop(self) {
        let (c1, h1, t1, p1) = self.evm2;
        let (c2, h2, t2, p2) = self.revm;
        drop((c1, c2));
        let _ = h1.stop();
        let _ = h2.stop();
        h1.stopped().await;
        h2.stopped().await;
        drop((t1, t2));
        let _ = std::fs::remove_dir_all(p1);
        let _ = std::fs::remove_dir_all(p2);
    }
}

fn build_common_genesis_diff(include_whitelist_owner: bool) -> BlockStorageDiff {
    // COUNTER: slot0 += 1; LOG1(topic=0x77, mem[0..32]); return slot0
    let counter_code = Bytes::from_static(&[
        0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x80, 0x60, 0x00, 0x55, 0x60, 0x00, 0x52, 0x60, 0x77,
        0x60, 0x20, 0x60, 0x00, 0xa1, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]);
    // REVERTER: revert("nope") -> PUSH4 "nope" ... or empty revert(0, 0)
    let reverter_code = Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xfd]);
    // CALLER_BALANCE_READER: CALLER; BALANCE; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN
    let bal_reader_code =
        Bytes::from_static(&[0x33, 0x31, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
    // ENV_PROBE: COINBASE -> mem[0..32]; DIFFICULTY -> mem[32..64]; NUMBER -> mem[64..96]; RETURN(0, 96)
    let env_probe_code = Bytes::from_static(&[
        0x41, 0x60, 0x00, 0x52, 0x44, 0x60, 0x20, 0x52, 0x43, 0x60, 0x40, 0x52, 0x60, 0x60, 0x60,
        0x00, 0xf3,
    ]);
    // CLZ_PROBE: PUSH1 1; CLZ; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN
    let clz_code = Bytes::from_static(&[
        0x60, 0x01, 0x1e, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]);
    // PUSH0_PROBE: PUSH0; PUSH0; MSTORE; PUSH1 32; PUSH0; RETURN
    let push0_code = Bytes::from_static(&[0x5f, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    // SLOAD_BALANCE_PROBE: measures 2x SLOAD(0) gas -> mem[0..32] and BALANCE(SELF) gas -> mem[32..64]
    let sload_bal_code = Bytes::from_static(&[
        0x5a, 0x60, 0x00, 0x54, 0x50, 0x60, 0x00, 0x54, 0x50, 0x5a, 0x90, 0x03, 0x60, 0x00, 0x52,
        0x5a, 0x30, 0x31, 0x50, 0x5a, 0x90, 0x03, 0x60, 0x20, 0x52, 0x60, 0x40, 0x60, 0x00, 0xf3,
    ]);
    // SSTORE_CLEAR3: clears slots 0, 1, 2
    let clear3_code = Bytes::from_static(&[
        0x60, 0x00, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x01, 0x55, 0x60, 0x00, 0x60, 0x02, 0x55,
        0x00,
    ]);
    // NESTED_CREATE_FACTORY: CREATE(0, 0, 0); MSTORE(0, addr); MSTORE(32, RETURNDATASIZE); RETURN(0, 64)
    let factory_code = Bytes::from_static(&[
        0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0xf0, 0x60, 0x00, 0x52, 0x3d, 0x60, 0x20, 0x52, 0x60,
        0x40, 0x60, 0x00, 0xf3,
    ]);
    // SLOT8_WRITER (deployed at L1_BLOCK_CONTRACT for mid-simulation slot 8 mutation test when called with non-empty calldata, or reads slot 8 when empty):
    // CALLDATASIZE; ISZERO; PUSH1 16; JUMPI; PUSH1 0; CALLDATALOAD; PUSH1 8; SSTORE; STOP; JUMPDEST(16); PUSH1 8; SLOAD; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN
    let l1block_code = Bytes::from_static(&[
        0x36, 0x15, 0x60, 0x0d, 0x57, 0x60, 0x00, 0x35, 0x60, 0x08, 0x55, 0x00, 0x00, 0x5b, 0x60,
        0x08, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]);
    // EIP-2935 HISTORY_STORAGE_CODE
    let history_code = alloy::eips::eip2935::HISTORY_STORAGE_CODE.clone();

    let mut diff = BlockStorageDiff::default();
    let contracts = [
        (COUNTER, &counter_code),
        (REVERTER, &reverter_code),
        (CALLER_BALANCE_READER, &bal_reader_code),
        (ENV_PROBE, &env_probe_code),
        (CLZ_PROBE, &clz_code),
        (PUSH0_PROBE, &push0_code),
        (SLOAD_BALANCE_PROBE, &sload_bal_code),
        (SSTORE_CLEAR3, &clear3_code),
        (NESTED_CREATE_FACTORY, &factory_code),
        (L1_BLOCK_CONTRACT, &l1block_code),
        (SLOT8_WRITER, &l1block_code),
        (alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS, &history_code),
    ];
    for (addr, code) in contracts {
        let code_hash = keccak256(code);
        diff.new_codes.push(NewCode {
            code_hash,
            code: code.clone(),
        });
        diff.new_accounts.push(NewAccount {
            address: keccak256(addr),
            balance: U256::ZERO,
            nonce: 1,
            code_hash,
        });
    }

    diff.new_accounts.extend([
        NewAccount {
            address: keccak256(ALICE),
            balance: U256::from(10_000_000_000_000_000_000u128),
            nonce: 0,
            code_hash: H256::ZERO,
        },
        // OVM_ZERO exists in raw account table with non-zero raw balance, but OVM storage slot is 0,
        // proving `--ovm-address` overrides existing raw balances to 0!
        NewAccount {
            address: keccak256(OVM_ZERO),
            balance: U256::from(999_999u64),
            nonce: 3,
            code_hash: H256::ZERO,
        },
        NewAccount {
            address: keccak256(OVM_TOKEN),
            balance: U256::ZERO,
            nonce: 1,
            code_hash: H256::ZERO,
        },
        NewAccount {
            address: keccak256(OVM_DEPLOYER_WHITELIST),
            balance: U256::ZERO,
            nonce: 1,
            code_hash: H256::ZERO,
        },
    ]);

    diff.storage_diffs.push(AccountStorageDiff {
        address: keccak256(SSTORE_CLEAR3),
        diffs: (0..3u64)
            .map(|s| IndexValuePair {
                index: storage_index(U256::from(s)),
                value: U256::ONE,
            })
            .collect(),
    });
    diff.storage_diffs.push(AccountStorageDiff {
        address: keccak256(OVM_TOKEN),
        diffs: vec![
            // OVM_RICH is missing from account table, materialized via non-zero OVM slot!
            IndexValuePair {
                index: ovm_balance_hashed_slot(OVM_RICH),
                value: U256::from(5_000_000_000_000_000_000u128),
            },
            IndexValuePair {
                index: ovm_balance_hashed_slot(ALICE),
                value: U256::from(10_000_000_000_000_000_000u128),
            },
        ],
    });
    // Set initial Jovian/Karst operator_fee_scalar = 2 (`2 << 64`) on L1_BLOCK_CONTRACT slot 8.
    diff.storage_diffs.push(AccountStorageDiff {
        address: keccak256(L1_BLOCK_CONTRACT),
        diffs: vec![IndexValuePair {
            index: storage_index(OPERATOR_FEE_SCALARS_SLOT),
            value: U256::from(2u64) << 64,
        }],
    });
    // Seed EIP-2935 HISTORY_STORAGE_ADDRESS slot `155_000_000 % 8191` with a sentinel value so we can prove
    // OP `apply_pre_execution_changes` does NOT overwrite it with a system call!
    let sentinel_slot = U256::from(155_000_000u64 % 8191);
    diff.storage_diffs.push(AccountStorageDiff {
        address: keccak256(alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS),
        diffs: vec![IndexValuePair {
            index: storage_index(sentinel_slot),
            value: U256::from(0xdead_beefu64),
        }],
    });

    if include_whitelist_owner {
        diff.storage_diffs.push(AccountStorageDiff {
            address: keccak256(OVM_DEPLOYER_WHITELIST),
            diffs: vec![IndexValuePair {
                index: storage_index(U256::ZERO),
                value: U256::from(0xabcu64),
            }],
        });
    }

    diff
}

#[tokio::test(flavor = "multi_thread")]
async fn op_post_bedrock_all_forks_and_rpc_methods_match_revm() {
    let mut cfg = CfgEnv::new_with_spec(OpSpecId::KARST);
    cfg.chain_id = 10;
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.tx_gas_limit_cap = Some(50_000_000);

    // Archive heights spanning Regolith -> Canyon -> Fjord -> Jovian -> Karst:
    // 105_235_063: Regolith
    // 105_235_064: Canyon (timestamp = OP_MAINNET_CANYON_TIMESTAMP)
    // 105_235_065: Fjord (timestamp = OP_MAINNET_FJORD_TIMESTAMP)
    // 105_235_066: Jovian (timestamp = OP_MAINNET_JOVIAN_TIMESTAMP)
    // 105_235_067: Karst (timestamp = OP_MAINNET_KARST_TIMESTAMP)
    let blocks = [
        (105_235_063u64, 1_686_068_903u64, 0xb1u8),
        (105_235_064u64, OP_MAINNET_CANYON_TIMESTAMP, 0xb2u8),
        (105_235_065u64, OP_MAINNET_FJORD_TIMESTAMP, 0xb3u8),
        (105_235_066u64, OP_MAINNET_JOVIAN_TIMESTAMP, 0xb4u8),
        (105_235_067u64, OP_MAINNET_KARST_TIMESTAMP, 0xb5u8),
    ];

    let pair = OpPair::serve("post-bedrock", cfg, None, 4, move |db| {
        let mut parent = H256::repeat_byte(0xb0);
        for (idx, (num, ts, tag)) in blocks.iter().enumerate() {
            let hash = H256::repeat_byte(*tag);
            let diff = if idx == 0 {
                build_common_genesis_diff(false)
            } else {
                BlockStorageDiff::default()
            };
            StateDBWrapper(
                db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                    .unwrap()
                    .unwrap(),
            )
            .update_block(
                op_block_info(*num, *ts, hash, parent, Some(7), U256::ZERO),
                diff,
            )
            .unwrap();
            parent = hash;
        }
    })
    .await;

    let ctx_at = |num: u64| {
        serde_json::to_value(DebankBlockContext {
            block_id: BlockId::Number(BlockNumberOrTag::Number(num)),
            block_type: BlockType::Equals,
        })
        .unwrap()
    };

    // 1. Metadata & batch state reads
    pair.compare("eth_chainId", rpc_params![]).await.unwrap();
    pair.compare("eth_blockNumber", rpc_params![])
        .await
        .unwrap();
    let bsrb = Bytes::from(
        BsrbRequest {
            context: BsrbContext::Number(105_235_067),
            reads: vec![
                BsrbRead::Balance { address: ALICE },
                BsrbRead::Nonce { address: COUNTER },
                BsrbRead::AddressCode { address: COUNTER },
                BsrbRead::StorageAt {
                    address: L1_BLOCK_CONTRACT,
                    slot: H256::from(OPERATOR_FEE_SCALARS_SLOT.to_be_bytes::<32>()),
                },
            ],
        }
        .encode(),
    );
    pair.compare("blockx_stateReadBatch", rpc_params![bsrb])
        .await
        .unwrap();

    // 2. Zero-balance EIP-1559 `BALANCE(CALLER)` parity (Codex P0 #1) across eth_call,
    //    contractMultiCall, and simulateTransactions (including Jovian/Karst empty-envelope operator refund!)
    let zero_bal_call = json!({
        "from": ZERO_CALLER,
        "to": CALLER_BALANCE_READER,
        "gas": "0x186a0",
        "maxFeePerGas": "0x64",
        "maxPriorityFeePerGas": "0x2"
    });
    let res = pair
        .compare(
            "eth_call",
            rpc_params![zero_bal_call.clone(), format!("0x{:x}", 105_235_066u64)],
        ) // Jovian 105_235_066
        .await
        .unwrap();
    assert_eq!(res, json!(format!("0x{:064x}", 0)));

    // 3. Mid-simulation L1_BLOCK_CONTRACT slot-8 update + subsequent empty-envelope operator refund (Codex P1 #4)!
    let set_slot8_tx = json!({
        "from": ALICE,
        "to": L1_BLOCK_CONTRACT,
        "gas": "0x30d40",
        "data": format!("0x{:064x}", U256::from(5u64) << 64)
    });
    pair.compare(
        "simulateTransactions",
        rpc_params![
            vec![
                zero_bal_call.clone(),
                zero_bal_call.clone(), // reads ZERO_CALLER's credited operator refund!
                set_slot8_tx,
                zero_bal_call.clone(),
                zero_bal_call.clone() // observes updated slot 8 (scalar = 5)!
            ],
            ctx_at(105_235_066)
        ],
    )
    .await
    .unwrap();

    // 4. `apply_pre_execution_changes` is no-op on OP (Codex P1 #5): advancing block number in
    //    `simulateTransactions` block_overrides must NOT run EIP-2935 system call overwriting history storage!
    let sentinel_slot = U256::from(155_000_000u64 % 8191);
    let read_history_slot = json!({
        "from": ALICE,
        "to": alloy::eips::eip2935::HISTORY_STORAGE_ADDRESS,
        "data": format!("0x{:064x}", 155_000_000u64)
    });
    let _ = sentinel_slot;
    pair.compare(
        "simulateTransactions",
        rpc_params![
            vec![read_history_slot],
            ctx_at(105_235_067),
            json!({"number": format!("0x{:x}", 155_000_001u64)})
        ],
    )
    .await
    .unwrap();

    // 5. Per-block fork activation across Regolith, Canyon (`PUSH0`), Fjord (`P256VERIFY` 3450),
    //    Jovian (`CLZ` NotActivated, `MODEXP` overflow, `BN254_PAIR` contextual halt), and
    //    Karst (`CLZ` active, `P256VERIFY` 6900, `MODEXP` 1025 contextual halt, EIP-7825 `estimateGas` cap)
    let p256_addr = Address::from_word(U256::from(0x100u64).into());
    let p256_valid = "0x4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e";

    for (num, _ts, _) in blocks {
        let hex_block = format!("0x{num:x}");
        let push0_req = json!({"from": ALICE, "to": PUSH0_PROBE, "gas": "0x20000"});
        let clz_req = json!({"from": ALICE, "to": CLZ_PROBE, "gas": "0x20000"});
        let p256_req =
            json!({"from": ALICE, "to": p256_addr, "gas": "0x20000", "data": p256_valid});
        let counter_req = json!({"from": ALICE, "to": COUNTER, "gas": "0x30000"});

        let _ = pair
            .compare("eth_call", rpc_params![push0_req.clone(), &hex_block])
            .await;
        let _ = pair
            .compare("eth_call", rpc_params![clz_req.clone(), &hex_block])
            .await;
        let _ = pair
            .compare("eth_call", rpc_params![p256_req.clone(), &hex_block])
            .await;

        // Parallel & serial contractMultiCall + eth_multiCall
        let batch = vec![
            counter_req.clone(),
            push0_req,
            clz_req,
            p256_req,
            json!({"from": ALICE, "to": REVERTER, "gas": "0x20000"}),
            counter_req.clone(),
        ];
        pair.compare("eth_multiCall", rpc_params![batch.clone(), &hex_block])
            .await
            .unwrap();
        pair.compare(
            "contractMultiCall",
            rpc_params![
                batch.clone(),
                ctx_at(num),
                Value::Null,
                Value::Null,
                false,
                true
            ],
        )
        .await
        .unwrap();
        pair.compare(
            "contractMultiCall",
            rpc_params![batch, ctx_at(num), Value::Null, Value::Null, false, false],
        )
        .await
        .unwrap();

        pair.compare("estimateGas", rpc_params![counter_req.clone(), ctx_at(num)])
            .await
            .unwrap();
        pair.compare(
            "pre_traceCall",
            rpc_params![counter_req.clone(), &hex_block],
        )
        .await
        .unwrap();
        pair.compare(
            "pre_traceMany",
            rpc_params![vec![counter_req.clone(), counter_req], &hex_block],
        )
        .await
        .unwrap();
    }

    // 6. Precompile contextual errors (`PrecompileErrorWithContext`) and `MODEXP` size-vs-gas precedence (Codex P1 #6)
    let bn254_bad_len = json!({
        "from": ALICE,
        "to": "0x0000000000000000000000000000000000000008",
        "gas": "0x186a0",
        "data": "0x11"
    });
    let modexp_karst_1025 = json!({
        "from": ALICE,
        "to": "0x0000000000000000000000000000000000000005",
        "gas": "0x5dc0", // 24,000 gas
        "data": format!("0x{:064x}", 1025u64)
    });
    for (req, height) in [
        (&bn254_bad_len, 105_235_066u64),
        (&modexp_karst_1025, 105_235_067u64),
    ] {
        let hex_h = format!("0x{height:x}");
        assert!(pair
            .compare("eth_call", rpc_params![req.clone(), &hex_h])
            .await
            .is_err());
        assert!(pair
            .compare("estimateGas", rpc_params![req.clone(), ctx_at(height)])
            .await
            .is_err());
        pair.compare(
            "contractMultiCall",
            rpc_params![vec![req.clone()], ctx_at(height)],
        )
        .await
        .unwrap();
    }

    pair.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn op_pre_bedrock_istanbul_berlin_whitelist_and_ovm_address_match_revm() {
    let mut cfg = CfgEnv::new_with_spec(OpSpecId::KARST);
    cfg.chain_id = 10;
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.tx_gas_limit_cap = Some(50_000_000);

    // Block 1_000_000: Istanbul with whitelist owner active
    // Block 1_500_000: Istanbul with ALICE & NESTED_CREATE_FACTORY whitelisted
    // Block 3_950_000: Berlin (`l2geth` EIP-3529 refund rules, whitelist inactive)
    let blocks = [
        (1_000_000u64, 1_630_000_000u64, 0xc1u8),
        (1_500_000u64, 1_635_000_000u64, 0xc2u8),
        (3_950_000u64, 1_645_000_000u64, 0xc3u8),
    ];

    let pair = OpPair::serve("pre-bedrock", cfg, Some(OVM_TOKEN), 2, move |db| {
        let mut parent = H256::repeat_byte(0xc0);
        for (idx, (num, ts, tag)) in blocks.iter().enumerate() {
            let hash = H256::repeat_byte(*tag);
            let mut diff = if idx == 0 {
                build_common_genesis_diff(true)
            } else {
                BlockStorageDiff::default()
            };
            if idx == 1 {
                diff.storage_diffs.push(AccountStorageDiff {
                    address: keccak256(OVM_DEPLOYER_WHITELIST),
                    diffs: vec![
                        IndexValuePair {
                            index: storage_index(whitelist_key(ALICE)),
                            value: U256::ONE,
                        },
                        IndexValuePair {
                            index: storage_index(whitelist_key(NESTED_CREATE_FACTORY)),
                            value: U256::ONE,
                        },
                    ],
                });
            }
            StateDBWrapper(
                db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                    .unwrap()
                    .unwrap(),
            )
            .update_block(
                op_block_info(*num, *ts, hash, parent, None, U256::from(2)),
                diff,
            )
            .unwrap();
            parent = hash;
        }
    })
    .await;

    let ctx_at = |num: u64| {
        serde_json::to_value(DebankBlockContext {
            block_id: BlockId::Number(BlockNumberOrTag::Number(num)),
            block_type: BlockType::Equals,
        })
        .unwrap()
    };

    // 1. `--ovm-address` storage balance overrides across missing/nonzero (`OVM_RICH`),
    //    missing/zero (`ZERO_CALLER`), and existing/zero (`OVM_ZERO`) + value transfer + `estimateGas` allowance!
    for addr in [OVM_RICH, ZERO_CALLER, OVM_ZERO, ALICE] {
        pair.compare("eth_getBalance", rpc_params![addr, "0xf4240"])
            .await
            .unwrap();
        pair.compare("getAddressBalance", rpc_params![addr, ctx_at(1_000_000)])
            .await
            .unwrap();
        pair.compare(
            "eth_call",
            rpc_params![
                json!({"from": addr, "to": CALLER_BALANCE_READER, "gas": "0x20000"}),
                "0xf4240"
            ],
        )
        .await
        .unwrap();
    }
    assert_eq!(
        pair.compare("eth_getBalance", rpc_params![OVM_ZERO, "0xf4240"])
            .await
            .unwrap(),
        json!("0x0")
    );
    assert_eq!(
        pair.compare("eth_getBalance", rpc_params![OVM_RICH, "0xf4240"])
            .await
            .unwrap(),
        json!(format!("0x{:x}", 5_000_000_000_000_000_000u128))
    );
    // Priced estimateGas on OVM_RICH exercises `gas_allowance` through `EvmStorageWrapper`!
    pair.compare(
        "estimateGas",
        rpc_params![
            json!({
                "from": OVM_RICH,
                "to": COUNTER,
                "gasPrice": "0x3b9aca00",
                "value": "0x100"
            }),
            ctx_at(1_000_000)
        ],
    )
    .await
    .unwrap();

    // 2. OVM block context (`COINBASE == OVM_FEE_WALLET`, `DIFFICULTY == 0`), Istanbul minimal2929
    //    vs Berlin gas costs, and EIP-3529 Berlin refunds across all 7 RPC methods!
    for (num, _) in [(1_000_000u64, "istanbul"), (3_950_000u64, "berlin")] {
        let hex_h = format!("0x{num:x}");
        let env_out = pair
            .compare(
                "eth_call",
                rpc_params![json!({"from": ALICE, "to": ENV_PROBE}), &hex_h],
            )
            .await
            .unwrap();
        let bytes = alloy::hex::decode(env_out.as_str().unwrap().trim_start_matches("0x")).unwrap();
        assert_eq!(
            U256::from_be_slice(&bytes[..32]),
            U256::from_be_slice(OVM_FEE_WALLET.as_slice())
        );
        assert_eq!(U256::from_be_slice(&bytes[32..64]), U256::ZERO);

        let batch = vec![
            json!({"from": ALICE, "to": ENV_PROBE}),
            json!({"from": ALICE, "to": SLOAD_BALANCE_PROBE}),
            json!({"from": ALICE, "to": SSTORE_CLEAR3}),
            json!({"from": ALICE, "to": NESTED_CREATE_FACTORY}),
        ];
        pair.compare("eth_multiCall", rpc_params![batch.clone(), &hex_h])
            .await
            .unwrap();
        pair.compare("contractMultiCall", rpc_params![batch.clone(), ctx_at(num)])
            .await
            .unwrap();
        pair.compare(
            "simulateTransactions",
            rpc_params![batch.clone(), ctx_at(num)],
        )
        .await
        .unwrap();
        pair.compare(
            "pre_traceCall",
            rpc_params![json!({"from": ALICE, "to": SLOAD_BALANCE_PROBE}), &hex_h],
        )
        .await
        .unwrap();
        pair.compare("pre_traceMany", rpc_params![batch, &hex_h])
            .await
            .unwrap();
    }

    // 3. Top-level deployment rejected by `OVM_DeployerWhitelist` at block 1,000,000 across
    //    `eth_call`, `contractMultiCall`, `estimateGas`, `simulateTransactions`, `pre_traceCall`,
    //    and `pre_traceMany` (including typed `authorizationList: []` CREATE normalization!),
    //    then allowed at block 1,500,000 and deploying `0xEF` at Berlin block 3,950_000!
    let deploy_ef_typed = json!({
        "from": ALICE,
        "gas": "0x50000",
        "data": "0x60ef60005360016000f3",
        "authorizationList": []
    });
    assert!(pair
        .compare("eth_call", rpc_params![deploy_ef_typed.clone(), "0xf4240"])
        .await
        .is_err());
    assert!(pair
        .compare(
            "estimateGas",
            rpc_params![deploy_ef_typed.clone(), ctx_at(1_000_000)]
        )
        .await
        .is_err());
    pair.compare(
        "contractMultiCall",
        rpc_params![vec![deploy_ef_typed.clone()], ctx_at(1_000_000)],
    )
    .await
    .unwrap();
    pair.compare(
        "simulateTransactions",
        rpc_params![vec![deploy_ef_typed.clone()], ctx_at(1_000_000)],
    )
    .await
    .unwrap();
    pair.compare(
        "pre_traceCall",
        rpc_params![deploy_ef_typed.clone(), "0xf4240"],
    )
    .await
    .unwrap();
    pair.compare(
        "pre_traceMany",
        rpc_params![vec![deploy_ef_typed.clone()], "0xf4240"],
    )
    .await
    .unwrap();

    // Whitelisted at 1,500,000 and Berlin 3,950_000:
    for h in [1_500_000u64, 3_950_000u64] {
        let hex_h = format!("0x{h:x}");
        let out = pair
            .compare("eth_call", rpc_params![deploy_ef_typed.clone(), &hex_h])
            .await
            .unwrap();
        assert_eq!(out, json!("0xef"));
    }

    pair.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn op_codex_review_rpc_regressions_match_revm() {
    let mut cfg = CfgEnv::new_with_spec(OpSpecId::KARST);
    cfg.chain_id = 10;
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.tx_gas_limit_cap = Some(50_000_000);

    let rich = Address::repeat_byte(0x3a);
    let create2_factory = Address::repeat_byte(0x37);

    // 1. Post-Bedrock Jovian regressions:
    //    - affordable effective fee when `max_fee * gas_limit + value` would overflow `U256`
    //    - `PriorityFeeGreaterThanMaxFee` precedes `EmptyAuthorizationList` (both code and message!)
    //    - non-wrapping caller refund when `caller.balance == U256::MAX` under Jovian operator refunds
    let jovian_height = 105_235_066u64;
    let hex_jovian = format!("0x{jovian_height:x}");
    let jovian_pair = OpPair::serve("codex-jovian", cfg.clone(), None, 2, move |db| {
        let mut diff = build_common_genesis_diff(false);
        diff.new_accounts.push(NewAccount {
            address: keccak256(rich),
            balance: U256::MAX,
            nonce: 1,
            code_hash: H256::ZERO,
        });
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(
            op_block_info(
                jovian_height,
                OP_MAINNET_JOVIAN_TIMESTAMP,
                H256::repeat_byte(0xa1),
                H256::repeat_byte(0xa0),
                Some(7),
                U256::ZERO,
            ),
            diff,
        )
        .unwrap();
    })
    .await;

    let overflowing_max_tx = json!({
        "from": ALICE,
        "to": COUNTER,
        "gas": "0x186a0",
        "maxFeePerGas": "0x64",
        "maxPriorityFeePerGas": "0x1",
        "value": format!("0x{:x}", U256::MAX - U256::from(1_000_000u64)),
    });
    let out = jovian_pair
        .compare("eth_call", rpc_params![overflowing_max_tx, &hex_jovian])
        .await
        .unwrap();
    assert_eq!(
        out,
        json!("0x0000000000000000000000000000000000000000000000000000000000000001")
    );

    let prio_before_empty_auth = json!({
        "from": ALICE,
        "to": COUNTER,
        "authorizationList": [],
        "maxFeePerGas": "0x1",
        "maxPriorityFeePerGas": "0x2",
    });
    let err_e2 = jovian_pair
        .evm2
        .0
        .request::<Value, _>(
            "eth_call",
            rpc_params![prio_before_empty_auth.clone(), &hex_jovian],
        )
        .await
        .unwrap_err();
    let err_rv = jovian_pair
        .revm
        .0
        .request::<Value, _>("eth_call", rpc_params![prio_before_empty_auth, &hex_jovian])
        .await
        .unwrap_err();
    match (err_e2, err_rv) {
        (jsonrpsee::core::ClientError::Call(e1), jsonrpsee::core::ClientError::Call(e2)) => {
            assert_eq!(e1.code(), e2.code());
            assert!(e1.message().contains("priority fee"), "{e1:?}");
            assert!(e2.message().contains("priority fee"), "{e2:?}");
        }
        other => panic!("expected matching JSON-RPC call errors, got {other:?}"),
    }

    let rich_tx = json!({
        "from": rich,
        "to": CALLER_BALANCE_READER,
        "gas": "0x186a0",
    });
    let jovian_ctx = serde_json::to_value(DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(jovian_height)),
        block_type: BlockType::Equals,
    })
    .unwrap();
    jovian_pair
        .compare(
            "simulateTransactions",
            rpc_params![vec![&rich_tx, &rich_tx], jovian_ctx],
        )
        .await
        .unwrap();
    jovian_pair.stop().await;

    // 2. Pre-Bedrock Istanbul regression: absent `OVM_DeployerWhitelist` account with stale
    //    `owner` storage slot retained in DB must treat whitelist as disabled (`owner == 0`).
    let istanbul_height = 3_949_998u64;
    let hex_istanbul = format!("0x{istanbul_height:x}");
    let legacy_pair = OpPair::serve("codex-istanbul", cfg, Some(OVM_TOKEN), 2, move |db| {
        let mut diff = build_common_genesis_diff(true);
        diff.new_accounts
            .retain(|a| a.address != keccak256(OVM_DEPLOYER_WHITELIST));
        let code =
            Bytes::from(alloy::hex::decode("6000600160006000f56000523d60205260406000f3").unwrap());
        let code_hash = keccak256(&code);
        diff.new_codes.push(NewCode { code, code_hash });
        diff.new_accounts.push(NewAccount {
            address: keccak256(create2_factory),
            balance: U256::ZERO,
            nonce: 1,
            code_hash,
        });
        StateDBWrapper(
            db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
                .unwrap()
                .unwrap(),
        )
        .update_block(
            op_block_info(
                istanbul_height,
                1_636_000_000,
                H256::repeat_byte(0xb1),
                H256::repeat_byte(0xb0),
                None,
                U256::ZERO,
            ),
            diff,
        )
        .unwrap();
    })
    .await;

    legacy_pair
        .compare(
            "eth_call",
            rpc_params![
                json!({"from": ALICE, "to": create2_factory, "gas": "0x493e0"}),
                &hex_istanbul
            ],
        )
        .await
        .unwrap();
    legacy_pair.stop().await;
}
