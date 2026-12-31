//! `--evm-type=citrea` over the RPC: `eth_estimateDiffSize` returns pure EVM
//! gas and the compressed L1 state-diff size, matching Citrea's wire format,
//! while `estimateGas` remains backwards-compatible (single U256 with L1
//! overhead included).

use alloy::primitives::keccak256;
use alloy::rpc::types::state::{AccountOverride, StateOverride};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use jsonrpsee::core::client::ClientT;
use jsonrpsee::http_client::HttpClientBuilder;
use jsonrpsee::rpc_params;
use leafage_evm_chains::citrea::l1_fee::{
    compressed_diff_size, diff_size_send_eth_eoa, SYSTEM_SIGNER,
};
use leafage_evm_chains::citrea::CitreaHardfork;
use leafage_evm_rpc::{ApiBuilder, DebankApiClient, MultiChainCfgEnv};
use leafage_evm_storage::{
    EvmStorageWrite, MultiStorage, StateDBProvider, StateDBWrapper, StateTree, StateTreeConfig,
};
use leafage_evm_types::{
    Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, Bytes, CallRequest,
    CfgEnv, MainnetSpecId, NewAccount, NewCode, H256, U256,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

fn block_info(number: u64, hash: H256, parent_hash: H256, l1_fee_rate: Option<u128>) -> BlockInfo {
    let mut info = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    info.inner.header.hash = hash;
    info.inner.header.inner.number = number;
    info.inner.header.inner.parent_hash = parent_hash;
    info.inner.header.inner.gas_limit = 10_000_000;
    info.inner.header.inner.base_fee_per_gas = Some(1_000_000);
    if let Some(rate) = l1_fee_rate {
        info.other
            .insert("l1FeeRate".to_string(), format!("{rate:#x}").into());
    }
    info
}

fn request(from: Address, to: Address, value: U256, data: Vec<u8>) -> CallRequest {
    CallRequest {
        inner: TransactionRequest::default()
            .from(from)
            .to(to)
            .value(value)
            .input(TransactionInput::new(Bytes::from(data))),
        other: Default::default(),
    }
}

fn parse_u64_hex(val: &Value, field: &str) -> u64 {
    let s = val[field]
        .as_str()
        .unwrap_or_else(|| panic!("missing string field {field} in {val}"));
    u64::from_str_radix(
        s.strip_prefix("0x")
            .unwrap_or_else(|| panic!("expected 0x prefix for {field}: {s}")),
        16,
    )
    .unwrap()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[tokio::test(flavor = "multi_thread")]
async fn citrea_estimate_diff_size_rpc() {
    let db_path = std::env::temp_dir().join(format!(
        "leafage-citrea-rpc-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();

    let sender = Address::repeat_byte(0x11);
    let eoa = Address::repeat_byte(0x22);
    let setter = Address::repeat_byte(0x33);
    // SSTORE(0, 1); STOP
    let setter_code = Bytes::from_static(&[0x60, 0x01, 0x5f, 0x55, 0x00]);
    let account = |address: Address, balance: U256, nonce: u64, code_hash: H256| NewAccount {
        address: keccak256(address.as_slice()),
        balance,
        nonce,
        code_hash,
    };

    let l1_fee_rate: u128 = 1_000_000;
    let base_fee: u128 = 1_000_000;
    let one_eth = U256::from(1_000_000_000_000_000_000u128);

    let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
    let genesis_hash = H256::repeat_byte(0xaa);
    let block1_hash = H256::repeat_byte(0xbb);
    let block2_hash = H256::repeat_byte(0xcc);

    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(
        block_info(0, genesis_hash, H256::ZERO, None),
        BlockStorageDiff {
            new_accounts: vec![
                account(sender, one_eth, 0, H256::ZERO),
                account(eoa, one_eth, 0, H256::ZERO),
                account(SYSTEM_SIGNER, one_eth, 0, H256::ZERO),
                account(setter, U256::ZERO, 1, keccak256(&setter_code)),
            ],
            new_codes: vec![NewCode {
                code_hash: keccak256(&setter_code),
                code: setter_code,
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
    // Block 1: no l1FeeRate (treated as 0).
    tree.update_block(
        block_info(1, block1_hash, genesis_hash, None),
        BlockStorageDiff::default(),
    )
    .unwrap();
    // Block 2 (latest): non-zero l1FeeRate.
    tree.update_block(
        block_info(2, block2_hash, block1_hash, Some(l1_fee_rate)),
        BlockStorageDiff::default(),
    )
    .unwrap();

    let mut cfg = CfgEnv::new_with_spec(CitreaHardfork::from(MainnetSpecId::OSAKA));
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 4114;

    let addr = format!("127.0.0.1:{}", free_port());
    let handle = ApiBuilder::new(tree.clone(), MultiChainCfgEnv::Citrea(cfg))
        .build_and_run(
            &addr,
            100,
            Duration::from_secs(10),
            false,
            false,
            "citrea-rpc-test".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();

    // 1. Contract call (SSTORE(0, 1)):
    //    uncompressed = (41+12)*32/100 + (36+32)*66/100 = 16 + 44 = 60
    //    compressed   = 60*48/100 + 2 = 30 (0x1e)
    let expected_sstore_diff = compressed_diff_size(16 + 44);
    let sstore_req = request(sender, setter, U256::ZERO, vec![]);
    let diff_res: Value = client
        .request("eth_estimateDiffSize", rpc_params![sstore_req.clone()])
        .await
        .unwrap();
    let pure_gas = parse_u64_hex(&diff_res, "gas");
    let diff_size = parse_u64_hex(&diff_res, "l1DiffSize");
    assert_eq!(diff_size, expected_sstore_diff, "{diff_res}");
    assert!(diff_res.get("l1_diff_size").is_none(), "must use camelCase");

    // Legacy estimateGas adds ceil(l1_fee_rate * l1_diff_size / base_fee) on top of pure EVM gas.
    let expected_overhead = ((l1_fee_rate * diff_size as u128) + base_fee - 1) / base_fee;
    let total_gas = DebankApiClient::estimate_gas(&client, sstore_req.clone(), None, None)
        .await
        .unwrap();
    assert_eq!(
        total_gas,
        U256::from(pure_gas) + U256::from(expected_overhead),
        "estimateGas must remain evm_gas + l1_overhead"
    );

    // 2. Block with no l1FeeRate (block 0x1): still returns the real l1DiffSize.
    let no_rate_res: Value = client
        .request(
            "eth_estimateDiffSize",
            rpc_params![sstore_req.clone(), "0x1"],
        )
        .await
        .unwrap();
    assert_eq!(parse_u64_hex(&no_rate_res, "gas"), pure_gas);
    assert_eq!(parse_u64_hex(&no_rate_res, "l1DiffSize"), expected_sstore_diff);

    // 3. Zero-value transfer to existing EOA: adds diff_size_send_eth_eoa() (19).
    let expected_sender_only_diff = compressed_diff_size(16);
    let zero_transfer_res: Value = client
        .request(
            "eth_estimateDiffSize",
            rpc_params![request(sender, eoa, U256::ZERO, vec![])],
        )
        .await
        .unwrap();
    assert_eq!(parse_u64_hex(&zero_transfer_res, "gas"), 21_000);
    assert_eq!(
        parse_u64_hex(&zero_transfer_res, "l1DiffSize"),
        expected_sender_only_diff + diff_size_send_eth_eoa() as u64,
        "{zero_transfer_res}"
    );

    // 4. Non-zero-value transfer to existing EOA: sender + receiver account diffs.
    let expected_two_eoa_diff = compressed_diff_size((53 + 53) * 32 / 100);
    let value_transfer_res: Value = client
        .request(
            "eth_estimateDiffSize",
            rpc_params![request(sender, eoa, U256::from(1u64), vec![])],
        )
        .await
        .unwrap();
    assert_eq!(parse_u64_hex(&value_transfer_res, "gas"), 21_000);
    assert_eq!(
        parse_u64_hex(&value_transfer_res, "l1DiffSize"),
        expected_two_eoa_diff,
        "{value_transfer_res}"
    );

    // 5. State overrides: pre-populate slot 0 = 1 so SSTORE(0, 1) does not modify storage.
    let mut storage = alloy::primitives::map::HashMap::default();
    storage.insert(H256::ZERO, H256::from(U256::from(1u64)));
    let mut state_override = StateOverride::default();
    state_override.insert(
        setter,
        AccountOverride {
            state_diff: Some(storage),
            ..Default::default()
        },
    );
    let override_res: Value = client
        .request(
            "eth_estimateDiffSize",
            rpc_params![sstore_req.clone(), "latest", state_override],
        )
        .await
        .unwrap();
    assert_eq!(
        parse_u64_hex(&override_res, "l1DiffSize"),
        expected_sender_only_diff,
        "{override_res}"
    );

    // 6. SYSTEM_SIGNER still gets real l1DiffSize from eth_estimateDiffSize,
    //    while estimateGas skips L1 overhead for SYSTEM_SIGNER.
    let sys_req = request(SYSTEM_SIGNER, setter, U256::ZERO, vec![]);
    let sys_diff_res: Value = client
        .request("eth_estimateDiffSize", rpc_params![sys_req.clone()])
        .await
        .unwrap();
    assert_eq!(
        parse_u64_hex(&sys_diff_res, "l1DiffSize"),
        expected_sstore_diff
    );
    let sys_estimate = DebankApiClient::estimate_gas(&client, sys_req, None, None)
        .await
        .unwrap();
    assert_eq!(sys_estimate, U256::from(parse_u64_hex(&sys_diff_res, "gas")));

    handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}
