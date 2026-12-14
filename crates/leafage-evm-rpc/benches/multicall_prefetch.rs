//! End-to-end contractMultiCall benchmark for the account/code
//! prefetch: one 20-call multicall (the leafage-py chunk size) against
//! 20 distinct contracts, each executing `SLOAD(0); RETURN`, served by
//! a real RocksDB-backed StateTree behind a jsonrpsee HTTP server.
//!
//! Two servers isolate the two regimes:
//! - `cold_block_cache_miss`: the CacheDiskLayer caches are off,
//!   the DB is flushed to SST, the RocksDB block cache is squeezed to
//!   1MB, and every iteration calls the next of 1000 disjoint 20-
//!   contract sets (~15MB of state), so by the time a set comes around
//!   again its blocks have been evicted — every account/code/storage
//!   read is a real block-cache miss. This is the first-touch path the
//!   prefetch batches: 2 MultiGets instead of 40 scalar point reads
//!   (storage stays on demand).
//! - `warm_cache_enabled`: one fixed set, CacheDiskLayer caches on and warmed
//!   after the first iteration, so the prefetch resolves from cache —
//!   this variant guards against a regression on the hot path.
//!
//! Compare against the pre-prefetch baseline:
//!   git stash push -- crates/leafage-evm-rpc/src/api_impl/debank.rs
//!   cargo bench -p leafage-evm-rpc --bench multicall_prefetch -- --save-baseline noprefetch
//!   git stash pop
//!   cargo bench -p leafage-evm-rpc --bench multicall_prefetch -- --baseline noprefetch

use alloy::primitives::keccak256;
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use jsonrpsee::http_client::{HttpClient, HttpClientBuilder};
use leafage_evm_rpc::{
    reset_multicall_prefetch_caches, set_multicall_prefetch_mode, ApiBuilder, DebankApiClient,
    MultiChainCfgEnv, MulticallPrefetchMode,
};
use leafage_evm_storage::{
    init_archive_schema, set_inverted_block_encoding, ArchiveSchema, EvmStorageWrite, MultiStorage,
    StateDBProvider, StateDBWrapper, StateTree, StateTreeConfig, StorageKind,
};
use leafage_evm_types::{
    AccountStorageDiff, Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff,
    Bytes, CallRequest, CfgEnv, DebankBlockContext, IndexValuePair, MainnetSpecId, NewAccount,
    NewCode, H256, U256,
};
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

const CALLS: usize = 20;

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

fn contract(n: usize) -> Address {
    Address::from_slice(&keccak256((n as u64).to_be_bytes())[..20])
}

/// Runtime code `PUSH1 0; SLOAD; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0;
/// RETURN` plus never-executed distinct LCG-filled padding, sized like
/// a small real contract so the code read dominates the account read
/// and SST blocks don't collapse under compression.
fn sload0_code(n: usize) -> Bytes {
    let mut code = vec![
        0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ];
    let mut x = n as u32 ^ 0x9e37_79b9;
    code.extend((0..500).map(|_| {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 16) as u8
    }));
    Bytes::from(code)
}

fn word(n: u64) -> Bytes {
    Bytes::from(U256::from(n).to_be_bytes::<32>().to_vec())
}

struct Fixture {
    rt: tokio::runtime::Runtime,
    client: HttpClient,
    request_sets: Vec<Vec<CallRequest>>,
    ctx: DebankBlockContext,
    _handle: jsonrpsee::server::ServerHandle,
    dir: std::path::PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn setup(enable_cache: bool, block_cache_mb: usize, sets: usize, addr: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "leafage-bench-multicall-prefetch-{}-{}",
        std::process::id(),
        enable_cache
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let alice = Address::repeat_byte(0x11);
    let mut genesis = BlockStorageDiff::default();
    genesis.new_accounts.push(NewAccount {
        address: keccak256(alice.as_slice()),
        balance: U256::from(1_000_000_000_000_000_000u128),
        nonce: 0,
        code_hash: H256::ZERO,
    });
    for n in 0..sets * CALLS {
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

    let db = MultiStorage::open(
        &dir,
        block_cache_mb,
        StorageKind::Rocksdb,
        false,
        false,
        false,
    )
    .unwrap();
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(block_info(0, H256::repeat_byte(0xaa), H256::ZERO), genesis)
    .unwrap();
    // Move the freshly written state out of the memtable: memtable point
    // reads are so cheap that batching would show nothing.
    if let MultiStorage::RocksDBState(inner) = &db {
        inner.flush_all();
    }
    let tree = Arc::new(
        StateTree::new(
            db,
            StateTreeConfig::new(4, 10000, 10000, 10000, enable_cache),
        )
        .unwrap(),
    );
    tree.update_block(
        block_info(1, H256::repeat_byte(0xbb), H256::repeat_byte(0xaa)),
        BlockStorageDiff::default(),
    )
    .unwrap();
    tree.update_block(
        block_info(2, H256::repeat_byte(0xcc), H256::repeat_byte(0xbb)),
        BlockStorageDiff::default(),
    )
    .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::AMSTERDAM);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 1;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let handle = rt
        .block_on(
            ApiBuilder::new(tree.clone(), MultiChainCfgEnv::Mainnet(cfg)).build_and_run(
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
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    let request_sets = (0..sets)
        .map(|s| {
            (0..CALLS)
                .map(|i| CallRequest {
                    inner: TransactionRequest::default()
                        .from(alice)
                        .to(contract(s * CALLS + i)),
                    other: Default::default(),
                })
                .collect()
        })
        .collect();
    let ctx = DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(2)),
        block_type: leafage_evm_types::BlockType::Equals,
    };
    Fixture {
        rt,
        client,
        request_sets,
        ctx,
        _handle: handle,
        dir,
    }
}

fn run_multicall(fixture: &Fixture, set: usize) {
    fixture.rt.block_on(async {
        let resp = DebankApiClient::contract_multi_call(
            &fixture.client,
            fixture.request_sets[set].clone(),
            Some(fixture.ctx.clone()),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(resp.stats.success, "{:?}", resp.results);
        assert_eq!(resp.results.len(), CALLS);
        assert_eq!(resp.results[0].result, word((set * CALLS) as u64 + 1));
    })
}

fn bench_multicall(c: &mut Criterion) {
    set_multicall_prefetch_mode(MulticallPrefetchMode::Full);
    reset_multicall_prefetch_caches();

    let mut group = c.benchmark_group("multicall_20");
    group.throughput(Throughput::Elements(CALLS as u64));

    let cold = setup(false, 1, 1000, "127.0.0.1:18582");
    let next = Cell::new(0usize);
    group.bench_function("cold_block_cache_miss", |b| {
        b.iter(|| {
            let set = next.get();
            next.set((set + 1) % cold.request_sets.len());
            run_multicall(&cold, set)
        })
    });
    drop(cold);

    let warm = setup(true, 64, 1, "127.0.0.1:18583");
    group.bench_function("warm_cache_enabled", |b| b.iter(|| run_multicall(&warm, 0)));
    drop(warm);

    group.finish();
}

const EIP1967_IMPL_SLOT_BYTES: [u8; 32] = [
    0x36, 0x08, 0x94, 0xa1, 0x3b, 0xa1, 0xa3, 0x21, 0x06, 0x67, 0xc8, 0x28, 0x49, 0x2d, 0xb9, 0x8d,
    0xca, 0x3e, 0x20, 0x76, 0xcc, 0x37, 0x35, 0xa9, 0x20, 0xa3, 0xca, 0x50, 0x5d, 0x38, 0x2b, 0xbc,
];

fn eip1967_proxy_code() -> Bytes {
    let mut code = vec![0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x5f, 0x36, 0x5f, 0x7f];
    code.extend_from_slice(&EIP1967_IMPL_SLOT_BYTES);
    code.extend_from_slice(&[
        0x54, 0x5a, 0xf4, 0x3d, 0x5f, 0x5f, 0x3e, 0x60, 54, 0x57, 0x3d, 0x5f, 0xfd, 0x5b, 0x3d,
        0x5f, 0xf3,
    ]);
    Bytes::from(code)
}

fn erc20_balance_impl_code() -> Bytes {
    let mut code = vec![
        0x60, 36, 0x36, 0x10, 0x15, 0x60, 11, 0x57, 0x5f, 0x5f, 0xfd, 0x5b, 0x60, 4, 0x35, 0x73,
    ];
    code.extend_from_slice(&[0xff; 20]);
    code.extend_from_slice(&[
        0x16, 0x5f, 0x52, 0x60, 51, 0x60, 0x20, 0x52, 0x60, 0x40, 0x5f, 0x20, 0x54, 0x60, 7, 0x54,
        0x02, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ]);
    let mut x = 0xfeed_beef_u32;
    code.extend((0..500).map(|_| {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 16) as u8
    }));
    Bytes::from(code)
}

fn user_addr(n: usize) -> Address {
    Address::from_slice(&keccak256((1_000_000 + n as u64).to_be_bytes())[..20])
}

fn setup_archive_v4_multi_contract(sets: usize, addr: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "leafage-bench-v4-multicall-prefetch-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    init_archive_schema(&dir, ArchiveSchema::V4).unwrap();
    set_inverted_block_encoding(true);

    let alice = Address::repeat_byte(0x11);
    let mut diff1 = BlockStorageDiff::default();
    diff1.new_accounts.push(NewAccount {
        address: keccak256(alice.as_slice()),
        balance: U256::from(1_000_000_000_000_000_000u128),
        nonce: 0,
        code_hash: H256::ZERO,
    });
    for n in 0..sets * CALLS {
        let code = sload0_code(n);
        diff1.new_codes.push(NewCode {
            code_hash: keccak256(&code),
            code: code.clone(),
        });
        diff1.new_accounts.push(NewAccount {
            address: keccak256(contract(n).as_slice()),
            balance: U256::ZERO,
            nonce: 1,
            code_hash: keccak256(&code),
        });
        diff1.storage_diffs.push(AccountStorageDiff {
            address: keccak256(contract(n).as_slice()),
            diffs: vec![IndexValuePair {
                index: keccak256([0u8; 32]),
                value: U256::from(n as u64 + 1),
            }],
        });
    }

    let db = MultiStorage::open(&dir, 1, StorageKind::Rocksdb, true, false, false).unwrap();
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(block_info(1, H256::repeat_byte(0xa1), H256::ZERO), diff1)
    .unwrap();
    if let MultiStorage::RocksDBArchive(ref arch) = db {
        arch.flush().unwrap();
        arch.compact().unwrap();
    }

    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(2, 1000, 1000, 1000, false)).unwrap());
    tree.update_block(
        block_info(2, H256::repeat_byte(0xa2), H256::repeat_byte(0xa1)),
        BlockStorageDiff::default(),
    )
    .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::AMSTERDAM);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 1;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let handle = rt
        .block_on(
            ApiBuilder::new(tree, MultiChainCfgEnv::Mainnet(cfg)).build_and_run(
                addr,
                100,
                Duration::from_secs(10),
                false,
                false,
                "bench-v4".to_string(),
                100,
                1024,
            ),
        )
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    let request_sets = (0..sets)
        .map(|s| {
            (0..CALLS)
                .map(|i| CallRequest {
                    inner: TransactionRequest::default()
                        .from(alice)
                        .to(contract(s * CALLS + i)),
                    other: Default::default(),
                })
                .collect()
        })
        .collect();
    // Query historical block 1 so reads bypass StateTree diff layer 2 and hit Archive v4.
    let ctx = DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(1)),
        block_type: leafage_evm_types::BlockType::Equals,
    };
    Fixture {
        rt,
        client,
        request_sets,
        ctx,
        _handle: handle,
        dir,
    }
}

fn setup_proxy_erc20(archive_v4: bool, sets: usize, addr: &str) -> Fixture {
    let tag = if archive_v4 { "v4" } else { "snapshot" };
    let dir = std::env::temp_dir().join(format!(
        "leafage-bench-proxy-erc20-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    if archive_v4 {
        init_archive_schema(&dir, ArchiveSchema::V4).unwrap();
        set_inverted_block_encoding(true);
    }

    let alice = Address::repeat_byte(0x11);
    let proxy_addr = Address::repeat_byte(0x70);
    let impl_addr = Address::repeat_byte(0x80);
    let proxy_code = eip1967_proxy_code();
    let impl_code = erc20_balance_impl_code();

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
        balance: U256::from(1_000_000_000_000_000_000u128),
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
    let mut slots = Vec::with_capacity(sets * CALLS + 2);
    slots.push(IndexValuePair {
        index: keccak256(EIP1967_IMPL_SLOT_BYTES),
        value: U256::from_be_bytes(impl_word),
    });
    slots.push(IndexValuePair {
        index: keccak256(U256::from(7).to_be_bytes::<32>()),
        value: U256::from(1u64),
    });
    for n in 0..sets * CALLS {
        let u = user_addr(n);
        let mut pre = [0u8; 64];
        pre[12..32].copy_from_slice(u.as_slice());
        pre[32..64].copy_from_slice(&U256::from(51).to_be_bytes::<32>());
        let raw_slot = keccak256(pre);
        slots.push(IndexValuePair {
            index: keccak256(raw_slot.as_slice()),
            value: U256::from(n as u64 + 1),
        });
    }
    diff1.storage_diffs.push(AccountStorageDiff {
        address: keccak256(proxy_addr.as_slice()),
        diffs: slots,
    });

    let db = MultiStorage::open(&dir, 1, StorageKind::Rocksdb, archive_v4, false, false).unwrap();
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(block_info(1, H256::repeat_byte(0xb1), H256::ZERO), diff1)
    .unwrap();
    match &db {
        MultiStorage::RocksDBState(inner) => inner.flush_all(),
        MultiStorage::RocksDBArchive(arch) => {
            arch.flush().unwrap();
            arch.compact().unwrap();
        }
        _ => {}
    }

    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(2, 1000, 1000, 1000, false)).unwrap());
    tree.update_block(
        block_info(2, H256::repeat_byte(0xb2), H256::repeat_byte(0xb1)),
        BlockStorageDiff::default(),
    )
    .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::AMSTERDAM);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 1;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let handle = rt
        .block_on(
            ApiBuilder::new(tree, MultiChainCfgEnv::Mainnet(cfg)).build_and_run(
                addr,
                100,
                Duration::from_secs(10),
                false,
                false,
                format!("bench-proxy-{tag}"),
                100,
                1024,
            ),
        )
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    let request_sets = (0..sets)
        .map(|s| {
            (0..CALLS)
                .map(|i| {
                    let u = user_addr(s * CALLS + i);
                    let mut calldata = vec![0x70, 0xa0, 0x82, 0x31];
                    calldata.extend_from_slice(&[0u8; 12]);
                    calldata.extend_from_slice(u.as_slice());
                    CallRequest {
                        inner: TransactionRequest::default()
                            .from(alice)
                            .to(proxy_addr)
                            .input(TransactionInput::new(Bytes::from(calldata))),
                        other: Default::default(),
                    }
                })
                .collect()
        })
        .collect();
    let target_block = if archive_v4 { 1 } else { 2 };
    let ctx = DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(target_block)),
        block_type: leafage_evm_types::BlockType::Equals,
    };
    Fixture {
        rt,
        client,
        request_sets,
        ctx,
        _handle: handle,
        dir,
    }
}

fn bench_archive_v4_and_proxy_erc20(c: &mut Criterion) {
    let modes = [
        ("off", MulticallPrefetchMode::Off),
        (
            "accounts_code_only",
            MulticallPrefetchMode::AccountsAndCodeOnly,
        ),
        ("full_proxy_and_slots", MulticallPrefetchMode::Full),
    ];

    {
        let mut group = c.benchmark_group("archive_v4_multicall_20");
        group.throughput(Throughput::Elements(CALLS as u64));
        let v4_multi = setup_archive_v4_multi_contract(500, "127.0.0.1:18584");
        for (label, mode) in modes {
            set_multicall_prefetch_mode(mode);
            reset_multicall_prefetch_caches();
            let next = Cell::new(0usize);
            group.bench_function(label, |b| {
                b.iter(|| {
                    let set = next.get();
                    next.set((set + 1) % v4_multi.request_sets.len());
                    run_multicall(&v4_multi, set)
                })
            });
        }
        drop(v4_multi);
        group.finish();
    }

    for (backend_name, is_v4, addr) in [
        ("snapshot_rocksdb", false, "127.0.0.1:18585"),
        ("archive_v4", true, "127.0.0.1:18586"),
    ] {
        let mut group = c.benchmark_group(format!("proxy_erc20_balance_of_20/{backend_name}"));
        group.throughput(Throughput::Elements(CALLS as u64));
        // 4,000 sets * 20 calls = 80,000 distinct balance slots (~5.1 MiB raw),
        // exceeding the 1 MiB RocksDB block cache / v4 page cache budget so the
        // cold storage / uncached regime exercises real batched multi-reads.
        let fixture = setup_proxy_erc20(is_v4, 4000, addr);
        for (label, mode) in modes {
            set_multicall_prefetch_mode(mode);
            reset_multicall_prefetch_caches();
            let next = Cell::new(0usize);
            group.bench_function(label, |b| {
                b.iter(|| {
                    let set = next.get();
                    next.set((set + 1) % fixture.request_sets.len());
                    run_multicall(&fixture, set)
                })
            });
        }
        drop(fixture);
        group.finish();
    }

    set_multicall_prefetch_mode(MulticallPrefetchMode::Full);
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(30);
    targets = bench_multicall, bench_archive_v4_and_proxy_erc20
}
criterion_main!(benches);
