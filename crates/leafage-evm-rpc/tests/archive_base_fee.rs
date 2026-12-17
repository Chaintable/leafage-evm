//! Archive-backed HTTP regression for headers that omit withdrawalsRoot.
use alloy::primitives::keccak256;
use alloy::rpc::types::TransactionRequest;
use jsonrpsee::{core::client::ClientT, http_client::HttpClientBuilder, rpc_params};
use leafage_evm_rpc::{ApiBuilder, DebankApiClient, EthApiClient, MultiChainCfgEnv};
use leafage_evm_storage::{
    EvmStorageWrite, MultiStorage, StateDBProvider, StateDBWrapper, StateTree, StateTreeConfig,
    StorageKind,
};
use leafage_evm_types::{
    Address, BlockId, BlockInfo, BlockNumberOrTag, BlockStorageDiff, Bytes, CallRequest, CfgEnv,
    MainnetSpecId, NewAccount, NewCode, U256,
};
use std::{sync::Arc, time::Duration};

#[tokio::test(flavor = "multi_thread")]
async fn archive_base_fee_reaches_http_and_evm() {
    for schema in [
        leafage_evm_storage::ArchiveSchema::V3,
        leafage_evm_storage::ArchiveSchema::V4,
    ] {
        for json in [
        include_str!("../../leafage-evm-storage/src/db_impl/rocksdb_impl/archive/testdata/apertum-genesis.json"),
        include_str!("../../leafage-evm-storage/src/db_impl/rocksdb_impl/archive/testdata/apertum-13496858.json"),
    ] {
        let block: BlockInfo = serde_json::from_str(json).unwrap();
        let height = block.header.number;
        let fee = block.header.base_fee_per_gas.unwrap();
        let path = std::env::temp_dir().join(format!("leafage-archive-basefee-{}-{height}-{schema:?}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).unwrap();
        leafage_evm_storage::init_archive_schema(&path, schema).unwrap();
        let contract = Address::repeat_byte(0x22);
        // BASEFEE; PUSH1 0; MSTORE; PUSH1 32; PUSH1 0; RETURN.
        let code: Bytes = "4860005260206000f3".parse().unwrap();
        let mut diff = BlockStorageDiff::default();
        diff.new_codes.push(NewCode { code_hash: keccak256(&code), code });
        diff.new_accounts.push(NewAccount { address: keccak256(contract), balance: U256::ZERO, nonce: 1, code_hash: diff.new_codes[0].code_hash });
        {
            let db = MultiStorage::open(&path, 64, StorageKind::Rocksdb, true, false, false).unwrap();
            StateDBWrapper(db.db_at(BlockId::Number(BlockNumberOrTag::Latest)).unwrap().unwrap()).update_block(block.clone(), diff).unwrap();
            if let MultiStorage::RocksDBArchive(archive) = &db { archive.flush().unwrap(); }
        }
        // Reopen to force reads through the persisted archive decoder.
        let db = MultiStorage::open(&path, 64, StorageKind::Rocksdb, true, false, false).unwrap();
        let tree = Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
        let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
        cfg.chain_id = 2786;
        cfg.disable_balance_check = true;
        cfg.disable_base_fee = true;
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);
        let handle = ApiBuilder::new(tree.clone(), MultiChainCfgEnv::Mainnet(cfg)).build_and_run(&addr.to_string(), 10, Duration::from_secs(30), true, false, "test".into(), 0, 128).await.unwrap();
        let client = HttpClientBuilder::default().build(format!("http://{addr}")).unwrap();
        for (method, key) in [("eth_getBlockByNumber", serde_json::json!(format!("0x{height:x}"))), ("eth_getBlockByHash", serde_json::json!(block.header.hash))] {
            let result: serde_json::Value = client.request(method, rpc_params![key, false]).await.unwrap();
            assert_eq!(result["baseFeePerGas"], format!("0x{fee:x}"), "{method}, height {height}");
        }
        let id = BlockId::Number(BlockNumberOrTag::Number(height));
        let expected = leafage_evm_types::calc_next_block_base_fee(block.header.gas_used, block.header.gas_limit, fee, leafage_evm_types::BaseFeeParams::ethereum());
        assert_eq!(EthApiClient::base_fee(&client, Some(id)).await.unwrap(), expected);
        let req = CallRequest { inner: TransactionRequest::default().to(contract).gas_limit(100_000), other: Default::default() };
        let output = EthApiClient::call(&client, req.clone(), id, None, None).await.unwrap();
        assert_eq!(U256::from_be_slice(&output), U256::from(fee));
        let multi = DebankApiClient::contract_multi_call(&client, vec![req], None, None, None, None, None, None).await.unwrap();
        assert_eq!(multi.results[0].code, 0);
        assert_eq!(U256::from_be_slice(&multi.results[0].result), U256::from(fee));
        eprintln!("{schema:?}, height {height}: block by number/hash, eth_baseFee, eth_call BASEFEE and contractMultiCall passed");
        handle.stop().unwrap();
        handle.stopped().await;
        drop(client);
        drop(tree);
        std::fs::remove_dir_all(path).unwrap();
    }
    }
}
