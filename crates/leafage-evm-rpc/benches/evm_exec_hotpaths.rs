//! End-to-end Criterion benchmarks for EVM execution & RPC hot paths:
//! - `arbitrum_contract_multicall_20`: 20-subcall `contractMultiCall` on Arbitrum Nitro (ArbOS 50)
//! - `arbitrum_estimate_gas_2kb`: `estimateGas` with 2 KiB calldata + Nitro L1 brotli poster gas
//! - `mainnet_contract_multicall_100`: 100-subcall `contractMultiCall` on Mainnet
//! - `mainnet_eth_call_nocache`: `eth_call` with `StateTree` cache off (measuring DB read count)
//!
//! Run: cargo +1.100.0 bench -p leafage-evm-rpc --bench evm_exec_hotpaths

use alloy::primitives::{address, keccak256};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use criterion::{criterion_group, criterion_main, Criterion};
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use leafage_evm_chains::arbitrum::ArbitrumHardfork;
use leafage_evm_rpc::{ApiBuilder, DebankApiClient, EthApiClient, MultiChainCfgEnv};
use leafage_evm_storage::{
    Evm2State, EvmStorageWrite, MultiStorage, RevmState, StateDBProvider, StateDBWrapper,
    StateTree, StateTreeConfig,
};
use leafage_evm_types::{
    AccountStorageDiff, Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff,
    Bytes, CallRequest, CfgEnv, DebankBlockContext, IndexValuePair, MainnetSpecId, NewAccount,
    NewCode, OpSpecId, H256, U256,
};
use std::sync::Arc;
use std::time::Duration;

const CALLS: usize = 100;
const ARBOS_STATE_ADDRESS: Address = address!("a4b05fffffffffffffffffffffffffffffffffff");
const OP_L1_BLOCK_CONTRACT: Address = address!("4200000000000000000000000000000000000015");

fn arbos_slot(storage_key: &[u8], offset: u64) -> H256 {
    let key = U256::from(offset).to_be_bytes::<32>();
    let mut page = keccak256([storage_key, &key[..31]].concat());
    page[31] = key[31];
    page
}

fn block_info(number: u64, hash: H256, parent_hash: H256, base_fee: u64) -> BlockInfo {
    let mut info = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    info.inner.header.hash = hash;
    info.inner.header.inner.number = number;
    info.inner.header.inner.parent_hash = parent_hash;
    info.inner.header.inner.gas_limit = 30_000_000;
    info.inner.header.inner.base_fee_per_gas = Some(base_fee);
    info.inner.header.inner.beneficiary = Address::repeat_byte(0xbe);
    info
}

fn contract(n: usize) -> Address {
    Address::from_slice(&keccak256((n as u64).to_be_bytes())[..20])
}

/// `PUSH1 0; SLOAD; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN`
fn sload0_code(n: usize) -> Bytes {
    let mut code = vec![
        0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ];
    code.push(n as u8);
    Bytes::from(code)
}

/// ~120k-gas loop + SLOAD contract so `estimateGas` executes ~13 binary-search probes.
fn estimate_target_code() -> Bytes {
    Bytes::from_static(&[
        0x60, 0x00, 0x54, 0x50, // PUSH1 0; SLOAD; POP
        0x61, 0x08, 0x00, // PUSH2 2048
        0x5b, // JUMPDEST (offset 7)
        0x60, 0x01, 0x90, 0x03, // PUSH1 1; SWAP1; SUB
        0x80, 0x60, 0x07, 0x57, // DUP1; PUSH1 7; JUMPI
        0x60, 0x20, 0x60, 0x00, 0xf3, // PUSH1 32; PUSH1 0; RETURN
    ])
}

struct BenchServer {
    rt: tokio::runtime::Runtime,
    client: HttpClient,
    multicall_requests: Vec<CallRequest>,
    estimate_request: CallRequest,
    single_call: CallRequest,
    block_id: BlockId,
    ctx: DebankBlockContext,
    _handle: jsonrpsee::server::ServerHandle,
    dir: std::path::PathBuf,
}

impl Drop for BenchServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn setup_server(
    tag: &str,
    multi_cfg: MultiChainCfgEnv,
    arbos_version: u64,
    use_evm2: bool,
    enable_cache: bool,
    addr: &str,
) -> BenchServer {
    let dir = std::env::temp_dir().join(format!(
        "leafage-bench-hotpaths-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let alice = Address::repeat_byte(0x11);
    let est_addr = Address::repeat_byte(0x55);
    let mut genesis = BlockStorageDiff::default();
    genesis.new_accounts.push(NewAccount {
        address: keccak256(alice.as_slice()),
        balance: U256::from(10_000_000_000_000_000_000u128),
        nonce: 0,
        code_hash: H256::ZERO,
    });

    // Populate ArbOS v50 + L1 pricing state so Arbitrum Nitro exercises full L1 poster gas.
    let l1_subspace = keccak256([0u8]);
    let l2_subspace = keccak256([1u8]);
    genesis.new_accounts.push(NewAccount {
        address: keccak256(ARBOS_STATE_ADDRESS.as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: H256::ZERO,
    });
    genesis.storage_diffs.push(AccountStorageDiff {
        address: keccak256(ARBOS_STATE_ADDRESS.as_slice()),
        diffs: vec![
            IndexValuePair {
                index: keccak256(arbos_slot(&[], 0).as_slice()),
                value: U256::from(arbos_version),
            },
            IndexValuePair {
                index: keccak256(arbos_slot(&[], 7).as_slice()),
                value: U256::from(1u64), // brotli_level = 1
            },
            IndexValuePair {
                index: keccak256(arbos_slot(l1_subspace.as_slice(), 7).as_slice()),
                value: U256::from(321_283_081u64), // price_per_unit
            },
            IndexValuePair {
                index: keccak256(arbos_slot(l2_subspace.as_slice(), 1).as_slice()),
                value: U256::from(32_000_000u64), // per_block_gas_limit
            },
            IndexValuePair {
                index: keccak256(arbos_slot(l2_subspace.as_slice(), 3).as_slice()),
                value: U256::from(100_000_000u64), // min_base_fee = 0.1 gwei
            },
            IndexValuePair {
                index: keccak256(arbos_slot(l2_subspace.as_slice(), 7).as_slice()),
                value: U256::from(32_000_000u64), // per_tx_gas_limit
            },
        ],
    });

    // Populate OP L1Block (`0x4200...0015`) account & Ecotone/Jovian scalars so OP benchmarks
    // exercise populated L1 & operator fee reads.
    genesis.new_accounts.push(NewAccount {
        address: keccak256(OP_L1_BLOCK_CONTRACT.as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: H256::ZERO,
    });
    genesis.storage_diffs.push(AccountStorageDiff {
        address: keccak256(OP_L1_BLOCK_CONTRACT.as_slice()),
        diffs: vec![
            IndexValuePair {
                index: keccak256(U256::from(1u64).to_be_bytes::<32>()),
                value: U256::from(1_000_000_000u64),
            },
            IndexValuePair {
                index: keccak256(U256::from(3u64).to_be_bytes::<32>()),
                value: U256::from(1_368u64) << 160,
            },
            IndexValuePair {
                index: keccak256(U256::from(7u64).to_be_bytes::<32>()),
                value: U256::from(100u64),
            },
            IndexValuePair {
                index: keccak256(U256::from(8u64).to_be_bytes::<32>()),
                value: (U256::from(2u64) << 64) | (U256::from(400u64) << 96),
            },
        ],
    });

    let est_code = estimate_target_code();
    genesis.new_codes.push(NewCode {
        code_hash: keccak256(&est_code),
        code: est_code.clone(),
    });
    genesis.new_accounts.push(NewAccount {
        address: keccak256(est_addr.as_slice()),
        balance: U256::ZERO,
        nonce: 1,
        code_hash: keccak256(&est_code),
    });
    genesis.storage_diffs.push(AccountStorageDiff {
        address: keccak256(est_addr.as_slice()),
        diffs: vec![IndexValuePair {
            index: keccak256([0u8; 32]),
            value: U256::from(99u64),
        }],
    });

    for n in 0..CALLS {
        let code = sload0_code(n);
        genesis.new_codes.push(NewCode {
            code_hash: keccak256(&code),
            code: code.clone(),
        });
        genesis.new_accounts.push(NewAccount {
            address: keccak256(contract(n).as_slice()),
            balance: U256::ZERO,
            nonce: 1,
            code_hash: keccak256(&code),
        });
        genesis.storage_diffs.push(AccountStorageDiff {
            address: keccak256(contract(n).as_slice()),
            diffs: vec![IndexValuePair {
                index: keccak256([0u8; 32]),
                value: U256::from(n as u64 + 1),
            }],
        });
    }

    let db = MultiStorage::open(&dir, 32, false, false, false).unwrap();
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(
        block_info(0, H256::repeat_byte(0xaa), H256::ZERO, 100_000_000),
        genesis,
    )
    .unwrap();
    if let MultiStorage::RocksDBState(inner) = &db {
        inner.flush_all();
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let tree_cfg = StateTreeConfig::new(4, 10000, 10000, 10000, enable_cache);
    let b1 = block_info(
        1,
        H256::repeat_byte(0xbb),
        H256::repeat_byte(0xaa),
        100_000_000,
    );
    let handle = if use_evm2 {
        let tree = Arc::new(StateTree::<_, Evm2State>::new(db, tree_cfg).unwrap());
        tree.update_block(b1, BlockStorageDiff::default()).unwrap();
        let evm2_cfg = leafage_evm_rpc::evm2::MultiChainCfgEnv::try_from(multi_cfg).unwrap();
        rt.block_on(
            leafage_evm_rpc::evm2::ApiBuilder::new(tree, evm2_cfg)
                .with_multicall_parallelism(1)
                .build_and_run(
                    addr,
                    100,
                    Duration::from_secs(10),
                    false,
                    false,
                    "bench-evm2".to_string(),
                    100,
                    1024,
                ),
        )
        .unwrap()
    } else {
        let tree = Arc::new(StateTree::<_, RevmState>::new(db, tree_cfg).unwrap());
        tree.update_block(b1, BlockStorageDiff::default()).unwrap();
        rt.block_on(
            ApiBuilder::new(tree, multi_cfg)
                .with_multicall_parallelism(1)
                .build_and_run(
                    addr,
                    100,
                    Duration::from_secs(10),
                    false,
                    false,
                    "bench".to_string(),
                    100,
                    1024,
                ),
        )
        .unwrap()
    };
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    let multicall_requests: Vec<CallRequest> = (0..CALLS)
        .map(|i| CallRequest {
            inner: TransactionRequest::default().from(alice).to(contract(i)),
            other: Default::default(),
        })
        .collect();
    let single_call = multicall_requests[0].clone();

    let calldata: Vec<u8> = (0..2048).map(|i| ((i * 37 + 13) % 251) as u8).collect();
    let estimate_request = CallRequest {
        inner: TransactionRequest::default()
            .from(alice)
            .to(est_addr)
            .gas_price(200_000_000)
            .input(TransactionInput::new(Bytes::from(calldata))),
        other: Default::default(),
    };

    let block_id = BlockId::Number(BlockNumberOrTag::Number(1));
    let ctx = DebankBlockContext {
        block_id,
        block_type: leafage_evm_types::BlockType::Equals,
    };

    BenchServer {
        rt,
        client,
        multicall_requests,
        estimate_request,
        single_call,
        block_id,
        ctx,
        _handle: handle,
        dir,
    }
}

fn bench_hotpaths(c: &mut Criterion) {
    let mut arb_cfg = CfgEnv::new_with_spec(ArbitrumHardfork::Osaka);
    arb_cfg.disable_balance_check = true;
    arb_cfg.disable_eip3607 = true;
    arb_cfg.disable_block_gas_limit = true;
    arb_cfg.disable_base_fee = true;
    arb_cfg.chain_id = 42161;
    let arb = setup_server(
        "arb",
        MultiChainCfgEnv::Arbitrum((arb_cfg.clone(), None)),
        50,
        false,
        true,
        "127.0.0.1:19891",
    );
    let arb_evm2 = setup_server(
        "arb-evm2",
        MultiChainCfgEnv::Arbitrum((arb_cfg.clone(), None)),
        50,
        true,
        true,
        "127.0.0.1:19894",
    );
    let arb61_revm = setup_server(
        "arb61-revm",
        MultiChainCfgEnv::Arbitrum((arb_cfg.clone(), None)),
        61,
        false,
        true,
        "127.0.0.1:19895",
    );
    let arb61_evm2 = setup_server(
        "arb61-evm2",
        MultiChainCfgEnv::Arbitrum((arb_cfg, None)),
        61,
        true,
        true,
        "127.0.0.1:19896",
    );

    let mut main_cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
    main_cfg.disable_balance_check = true;
    main_cfg.disable_eip3607 = true;
    main_cfg.disable_block_gas_limit = true;
    main_cfg.disable_base_fee = true;
    main_cfg.chain_id = 1;
    main_cfg.tx_gas_limit_cap = Some(100_000_000);
    let main_warm = setup_server(
        "main-warm",
        MultiChainCfgEnv::Mainnet(main_cfg.clone()),
        50,
        false,
        true,
        "127.0.0.1:19892",
    );
    let main_nocache = setup_server(
        "main-nocache",
        MultiChainCfgEnv::Mainnet(main_cfg),
        50,
        false,
        false,
        "127.0.0.1:19893",
    );

    let mut op_cfg = CfgEnv::new_with_spec(OpSpecId::KARST);
    op_cfg.disable_balance_check = true;
    op_cfg.disable_eip3607 = true;
    op_cfg.disable_block_gas_limit = true;
    op_cfg.disable_base_fee = true;
    op_cfg.chain_id = 10;
    op_cfg.tx_gas_limit_cap = Some(50_000_000);
    let op_pre_revm = setup_server(
        "op-pre-revm",
        MultiChainCfgEnv::Op(op_cfg.clone()),
        50,
        false,
        true,
        "127.0.0.1:19897",
    );
    let op_pre_evm2 = setup_server(
        "op-pre-evm2",
        MultiChainCfgEnv::Op(op_cfg.clone()),
        50,
        true,
        true,
        "127.0.0.1:19898",
    );
    // Unscheduled OP-Stack chain (chain_id = 845300) runs Post-Bedrock Karst at block 1.
    let mut op_karst_cfg = op_cfg;
    op_karst_cfg.chain_id = 845_300;
    let op_revm = setup_server(
        "op-revm",
        MultiChainCfgEnv::Op(op_karst_cfg.clone()),
        50,
        false,
        true,
        "127.0.0.1:19899",
    );
    let op_evm2 = setup_server(
        "op-evm2",
        MultiChainCfgEnv::Op(op_karst_cfg),
        50,
        true,
        true,
        "127.0.0.1:19900",
    );

    let mut group = c.benchmark_group("evm_exec_hotpaths");
    group.sample_size(40);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));

    group.bench_function("arbitrum_contract_multicall_100", |b| {
        b.iter(|| {
            arb.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &arb.client,
                    arb.multicall_requests.clone(),
                    Some(arb.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("arbitrum_estimate_gas_2kb", |b| {
        b.iter(|| {
            arb.rt.block_on(async {
                let gas = DebankApiClient::estimate_gas(
                    &arb.client,
                    arb.estimate_request.clone(),
                    Some(arb.ctx.clone()),
                    None,
                )
                .await
                .unwrap();
                assert!(gas > U256::ZERO);
            });
        });
    });

    group.bench_function("arbitrum_evm2_contract_multicall_100", |b| {
        b.iter(|| {
            arb_evm2.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &arb_evm2.client,
                    arb_evm2.multicall_requests.clone(),
                    Some(arb_evm2.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("arbitrum_evm2_estimate_gas_2kb", |b| {
        b.iter(|| {
            arb_evm2.rt.block_on(async {
                let gas = DebankApiClient::estimate_gas(
                    &arb_evm2.client,
                    arb_evm2.estimate_request.clone(),
                    Some(arb_evm2.ctx.clone()),
                    None,
                )
                .await
                .unwrap();
                assert!(gas > U256::ZERO);
            });
        });
    });

    group.bench_function("arbitrum_revm_multicall_arbos61_100", |b| {
        b.iter(|| {
            arb61_revm.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &arb61_revm.client,
                    arb61_revm.multicall_requests.clone(),
                    Some(arb61_revm.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("arbitrum_evm2_multicall_arbos61_100", |b| {
        b.iter(|| {
            arb61_evm2.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &arb61_evm2.client,
                    arb61_evm2.multicall_requests.clone(),
                    Some(arb61_evm2.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("mainnet_contract_multicall_100", |b| {
        b.iter(|| {
            main_warm.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &main_warm.client,
                    main_warm.multicall_requests.clone(),
                    Some(main_warm.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("mainnet_eth_call_nocache", |b| {
        b.iter(|| {
            main_nocache.rt.block_on(async {
                let out = EthApiClient::call(
                    &main_nocache.client,
                    main_nocache.single_call.clone(),
                    main_nocache.block_id,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert_eq!(out.len(), 32);
            });
        });
    });

    group.bench_function("op_revm_contract_multicall_100", |b| {
        b.iter(|| {
            op_revm.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &op_revm.client,
                    op_revm.multicall_requests.clone(),
                    Some(op_revm.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("op_evm2_contract_multicall_100", |b| {
        b.iter(|| {
            op_evm2.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &op_evm2.client,
                    op_evm2.multicall_requests.clone(),
                    Some(op_evm2.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("op_revm_estimate_gas_2kb", |b| {
        b.iter(|| {
            op_revm.rt.block_on(async {
                let gas = DebankApiClient::estimate_gas(
                    &op_revm.client,
                    op_revm.estimate_request.clone(),
                    Some(op_revm.ctx.clone()),
                    None,
                )
                .await
                .unwrap();
                assert!(gas > U256::ZERO);
            });
        });
    });

    group.bench_function("op_evm2_estimate_gas_2kb", |b| {
        b.iter(|| {
            op_evm2.rt.block_on(async {
                let gas = DebankApiClient::estimate_gas(
                    &op_evm2.client,
                    op_evm2.estimate_request.clone(),
                    Some(op_evm2.ctx.clone()),
                    None,
                )
                .await
                .unwrap();
                assert!(gas > U256::ZERO);
            });
        });
    });

    group.bench_function("op_pre_bedrock_revm_multicall_100", |b| {
        b.iter(|| {
            op_pre_revm.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &op_pre_revm.client,
                    op_pre_revm.multicall_requests.clone(),
                    Some(op_pre_revm.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.bench_function("op_pre_bedrock_evm2_multicall_100", |b| {
        b.iter(|| {
            op_pre_evm2.rt.block_on(async {
                let resp = DebankApiClient::contract_multi_call(
                    &op_pre_evm2.client,
                    op_pre_evm2.multicall_requests.clone(),
                    Some(op_pre_evm2.ctx.clone()),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(resp.stats.success);
            });
        });
    });

    group.finish();
}

criterion_group!(benches, bench_hotpaths);
criterion_main!(benches);
