//! `--evm-type=conflux` over the RPC: the CIP-130 minimum gas limit and the
//! half-block cap of estimateGas, and `BLOCKHASH` and `BLOBBASEFEE` read
//! through the storage.

use alloy::primitives::keccak256;
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use jsonrpsee::http_client::HttpClientBuilder;
use leafage_evm_chains::conflux::ConfluxHardfork;
use leafage_evm_rpc::{ApiBuilder, DebankApiClient, EthApiClient, MultiChainCfgEnv};
use leafage_evm_storage::{
    EvmStorageWrite, MultiStorage, StateDBProvider, StateDBWrapper, StateTree, StateTreeConfig,
};
use leafage_evm_types::{
    Address, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, Bytes, CallRequest,
    CfgEnv, NewAccount, NewCode, H256, U256,
};
use std::sync::Arc;
use std::time::Duration;

fn block_info(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
    let mut info = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    info.inner.header.hash = hash;
    info.inner.header.inner.number = number;
    info.inner.header.inner.parent_hash = parent_hash;
    info.inner.header.inner.gas_limit = 30_000_000;
    info.inner.header.inner.base_fee_per_gas = Some(1);
    info
}

fn request(from: Address, to: Address, data: Vec<u8>, gas: Option<u64>) -> CallRequest {
    let mut tx = TransactionRequest::default()
        .from(from)
        .to(to)
        .input(TransactionInput::new(Bytes::from(data)));
    if let Some(gas) = gas {
        tx = tx.gas_limit(gas);
    }
    CallRequest {
        inner: tx,
        other: Default::default(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn conflux_rpc_follows_espace_rules() {
    let db_path = std::env::temp_dir().join(format!(
        "leafage-conflux-rpc-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&db_path);
    std::fs::create_dir_all(&db_path).unwrap();

    let sender = Address::repeat_byte(0x11);
    let eoa = Address::repeat_byte(0x22);
    let reader = Address::repeat_byte(0x33);
    let high_gas = Address::repeat_byte(0x44);
    // mstore(0, blockhash(number())); mstore(32, blockhash(number() - 1));
    // mstore(64, blobbasefee()); return(0, 96)
    let reader_code = Bytes::from_static(&[
        0x43, 0x40, 0x5f, 0x52, 0x60, 0x01, 0x43, 0x03, 0x40, 0x60, 0x20, 0x52, 0x4a, 0x60, 0x40,
        0x52, 0x60, 0x60, 0x5f, 0xf3,
    ]);
    // Expands memory to 96,001 words: about 18.3M gas.
    let high_gas_code = Bytes::from_static(&[0x5f, 0x62, 0x2e, 0xdf, 0xe0, 0x52, 0x00]);
    let account = |address: Address, nonce: u64, code_hash: H256| NewAccount {
        address: keccak256(address.as_slice()),
        balance: U256::from(1_000_000_000_000_000_000u128),
        nonce,
        code_hash,
    };

    let db = MultiStorage::open(&db_path, 64, false, false, false).unwrap();
    let genesis_hash = H256::repeat_byte(0xaa);
    let head_hash = H256::repeat_byte(0xbb);
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(
        block_info(0, genesis_hash, H256::ZERO),
        BlockStorageDiff {
            new_accounts: vec![
                account(sender, 0, H256::ZERO),
                account(reader, 1, keccak256(&reader_code)),
                account(high_gas, 1, keccak256(&high_gas_code)),
            ],
            new_codes: vec![
                NewCode {
                    code_hash: keccak256(&reader_code),
                    code: reader_code,
                },
                NewCode {
                    code_hash: keccak256(&high_gas_code),
                    code: high_gas_code,
                },
            ],
            ..Default::default()
        },
    )
    .unwrap();
    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
    tree.update_block(
        block_info(1, head_hash, genesis_hash),
        BlockStorageDiff::default(),
    )
    .unwrap();

    // A chain id other than mainnet's runs the latest version at any height.
    let mut cfg = CfgEnv::new_with_spec(ConfluxHardfork::V3_1);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = 71;
    cfg.tx_gas_limit_cap = Some(100_000_000);

    let addr = "127.0.0.1:18581";
    let handle = ApiBuilder::new(tree.clone(), MultiChainCfgEnv::Conflux(cfg))
        .build_and_run(
            addr,
            100,
            Duration::from_secs(10),
            false,
            false,
            "conflux-rpc-test".to_string(),
            100,
            1024,
        )
        .await
        .unwrap();
    let client = HttpClientBuilder::default()
        .build(format!("http://{addr}"))
        .unwrap();
    let latest = || BlockId::Number(BlockNumberOrTag::Latest);

    // The executing block's hash, its parent's, and a zero blob base fee.
    let output = EthApiClient::call(
        &client,
        request(sender, reader, vec![], None),
        latest(),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(&output[..32], head_hash.as_slice());
    assert_eq!(&output[32..64], genesis_hash.as_slice());
    assert_eq!(&output[64..], [0u8; 32].as_slice());

    // CIP-130: 1000 bytes of data need a limit of 100,000, though the call
    // uses 31,000 (the EIP-7623 floor).
    let data = vec![0u8; 1_000];
    assert!(EthApiClient::call(
        &client,
        request(sender, eoa, data.clone(), Some(99_999)),
        latest(),
        None,
        None,
    )
    .await
    .is_err());
    EthApiClient::call(
        &client,
        request(sender, eoa, data.clone(), Some(100_000)),
        latest(),
        None,
        None,
    )
    .await
    .unwrap();
    let estimate =
        DebankApiClient::estimate_gas(&client, request(sender, eoa, data, None), None, None)
            .await
            .unwrap();
    assert!(
        estimate >= U256::from(100_000) && estimate <= U256::from(101_500),
        "{estimate}"
    );

    // No estimate above half the block gas limit, though the block could fit
    // the transaction.
    let error =
        DebankApiClient::estimate_gas(&client, request(sender, high_gas, vec![], None), None, None)
            .await
            .unwrap_err();
    assert!(!error.to_string().is_empty());

    handle.stop().unwrap();
    let _ = std::fs::remove_dir_all(&db_path);
}
