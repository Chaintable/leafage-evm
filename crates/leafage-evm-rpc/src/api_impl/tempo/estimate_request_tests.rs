use super::*;
use crate::{api_impl::evm2::core::Api, DebankApiServer};
use alloy::primitives::{address, keccak256, Address, Signature, B256, U256};
use leafage_evm_chains::tempo::{fee_payer as fp, precompile::storage_types::StorageKey};
use evm2::bytecode::Bytecode;
use leafage_evm_storage::{BlockContext, BlockIndex, Evm2State, EvmStorageRead, StateDB};
use leafage_evm_types::{BlockId, BlockStorageDiff};
use serde_json::json;
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[derive(Clone, Debug, Default)]
struct EstimateState {
    block: BlockInfo,
    accounts: HashMap<B256, evm2::AccountInfo>,
    storage: HashMap<(B256, B256), U256>,
}

impl StateDB<Evm2State> for EstimateState {
    type Error = Infallible;
    fn basic(&self, address: B256) -> Result<Option<evm2::AccountInfo>, Self::Error> {
        Ok(self.accounts.get(&address).cloned())
    }
    fn code_by_hash(&self, _: B256) -> Result<Bytecode, Self::Error> {
        Ok(Bytecode::default())
    }
    fn storage(&self, address: B256, key: B256) -> Result<U256, Self::Error> {
        Ok(self
            .storage
            .get(&(address, key))
            .copied()
            .unwrap_or_default())
    }
    fn block_hash(&self, _: u64) -> Result<B256, Self::Error> {
        Ok(self.block.header.hash)
    }
}
impl BlockContext for EstimateState {
    type Error = Infallible;
    fn block_info(&self) -> Result<BlockInfo, Self::Error> {
        Ok(self.block.clone())
    }
    fn state_diff(&self) -> Result<BlockStorageDiff, Self::Error> {
        Ok(Default::default())
    }
}
impl BlockIndex for EstimateState {
    type Error = Infallible;
    fn get_block_by_id(&self, _: BlockId) -> Result<Option<BlockInfo>, Self::Error> {
        Ok(Some(self.block.clone()))
    }
}
impl EvmStorageRead<Evm2State> for EstimateState {
    type Error = Infallible;
    type StateDB = Self;
    fn state_at(&self, _: BlockId) -> Result<Option<Self>, Self::Error> {
        Ok(Some(self.clone()))
    }
}

#[tokio::test]
async fn formal_t11_rpc_uses_requested_timestamp_for_strict_abi() {
    use alloy::sol_types::SolCall;
    use leafage_evm_chains::tempo::precompile::{
        address_registry::IAddressRegistry, ADDRESS_REGISTRY_ADDRESS,
    };

    let canonical = IAddressRegistry::isVirtualAddressCall {
        addr: Address::repeat_byte(0x11),
    }
    .abi_encode();
    let mut trailing = canonical.clone();
    trailing.extend([0; 32]);
    // Deliberately return to a historical timestamp after testing the active fork.
    for timestamp in [
        1_789_048_799u64,
        1_789_048_800,
        1_789_048_801,
        1_789_048_799,
    ] {
        for use_override in [false, true] {
            let mut db = EstimateState::default();
            db.block.header.number = 100;
            db.block.header.timestamp = if use_override {
                1_789_048_801
            } else {
                timestamp
            };
            db.block.header.gas_limit = 100_000_000;
            let core = ApiImpl {
                db,
                evm_cfg: tests::review_api().evm_cfg,
                historical_client: None,
                historical_height: None,
                rpc_block_zero: None,
                upstream_client: None,
                forward_simulate: false,
                forward_estimategas: false,
                hotspot_collector: None,
            };
            let api = Api::new(core);
            let mut module = crate::EthApiServer::into_rpc(api.clone());
            module.merge(DebankApiServer::into_rpc(api)).unwrap();
            let overrides = use_override.then(|| json!({"time": format!("0x{timestamp:x}")}));
            for (data, malformed) in [(&canonical, false), (&trailing, true)] {
                let request = json!({
                    "from": Address::repeat_byte(0x11), "to": ADDRESS_REGISTRY_ADDRESS,
                    "gas": "0xf4240", "data": alloy::primitives::Bytes::copy_from_slice(data),
                });
                for (method, params) in [
                    ("eth_call", json!([request, "0x64", null, overrides])),
                    (
                        "estimateGas",
                        json!([request, {"block_id":"0x64","type":"Equals"}, overrides]),
                    ),
                ] {
                    let raw = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params})
                        .to_string();
                    let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
                    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
                    let must_revert = malformed && timestamp >= 1_789_048_800;
                    assert_eq!(
                        response.get("error").is_some(),
                        must_revert,
                        "{method} timestamp={timestamp} override={use_override}: {response}"
                    );
                    if !must_revert && method == "eth_call" {
                        assert_eq!(response["result"], json!(format!("0x{}", "00".repeat(32))));
                    }
                    if must_revert {
                        // Both report -39000; the message formats still differ.
                        if method == "estimateGas" {
                            assert_eq!(response["error"], json!({"code": -39000, "message": ""}));
                        } else {
                            assert_eq!(
                                response["error"],
                                json!({"code": -39000, "message": "Reverted: \"\""})
                            );
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn review_signed_sponsor_estimate_dispatch_uses_state_nonce_without_fallback() {
    let caller = address!("1111111111111111111111111111111111111111");
    let to = Address::repeat_byte(0x22);
    let token = address!("20c0000000000000000000000000000000000000");
    let signature = Signature::new(U256::ONE, U256::ONE, false);
    let payer_for_nonce = |nonce| {
        fp::recover_fee_payer(
            &signature,
            4217,
            0,
            1_000_000_000_000,
            1_000_000,
            &[fp::Call {
                to: Some(to),
                value: U256::ZERO,
                input: Default::default(),
            }],
            &Default::default(),
            U256::ZERO,
            nonce,
            None,
            None,
            Some(token),
            caller,
            &[],
            None,
        )
        .unwrap()
    };
    let request = json!({
        "from":caller,"to":to,"gas":"0xf4240","nonce":"0x0","chainId":"0x1079",
        "maxFeePerGas":"0xe8d4a51000","maxPriorityFeePerGas":"0x0",
        "feeToken":token,"feePayerSignature":signature
    });
    let mut db = EstimateState::default();
    db.block.header.number = 100;
    db.block.header.timestamp = 1_788_743_086;
    db.block.header.gas_limit = 100_000_000;
    db.accounts.insert(
        keccak256(caller),
        evm2::AccountInfo {
            nonce: 7,
            ..Default::default()
        },
    );
    let marker = Bytecode::new_legacy(alloy::primitives::bytes!("ef"));
    db.accounts.insert(
        keccak256(token),
        evm2::AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), Some(marker)),
    );
    // A paid request must carry canonical USD metadata, not only the token marker.
    let mut currency = [0u8; 32];
    currency[..3].copy_from_slice(b"USD");
    currency[31] = 6;
    db.storage.insert(
        (
            keccak256(token),
            keccak256(U256::from(4).to_be_bytes::<32>()),
        ),
        U256::from_be_bytes(currency),
    );
    // Estimation clears the request nonce, so only the sponsor recovered from
    // the state nonce (7) is funded; the signed nonce (0) yields another payer.
    db.storage.insert(
        (
            keccak256(token),
            keccak256(
                payer_for_nonce(7)
                    .mapping_slot(U256::from(9))
                    .to_be_bytes::<32>(),
            ),
        ),
        U256::from(2_000_000),
    );

    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let server = jsonrpsee::server::ServerBuilder::default()
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let mut fallback = jsonrpsee::RpcModule::new(fallback_calls.clone());
    fallback
        .register_method("estimateGas", |_, calls, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, jsonrpsee::types::ErrorObjectOwned>(U256::from(999_999))
        })
        .unwrap();
    let handle = server.start(fallback);

    for with_fallback in [false, true] {
        let core = ApiImpl {
            db: db.clone(),
            evm_cfg: tests::review_api().evm_cfg,
            historical_client: with_fallback.then(|| {
                jsonrpsee::http_client::HttpClientBuilder::default()
                    .build(&url)
                    .unwrap()
            }),
            historical_height: Some(101),
            rpc_block_zero: None,
            upstream_client: None,
            forward_simulate: false,
            forward_estimategas: false,
            hotspot_collector: None,
        };
        let module = DebankApiServer::into_rpc(Api::new(core));
        let raw = json!({"jsonrpc":"2.0","id":1,"method":"estimateGas", "params":[request,{"block_id":"0x64","type":"Equals"}]}).to_string();
        let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        let gas: U256 = serde_json::from_value(response["result"].clone()).unwrap();
        // Execution uses the state nonce (7), not the signed nonce (0): no 250k creation cost.
        assert!(
            gas >= U256::from(21_000) && gas < U256::from(22_000),
            "{gas}"
        );
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        // Like the official node, a missing nonce is filled with the state nonce
        // before the sponsor is recovered, so the request estimates locally.
        let mut missing_nonce = request.clone();
        missing_nonce.as_object_mut().unwrap().remove("nonce");
        let raw = json!({"jsonrpc":"2.0","id":2,"method":"estimateGas", "params":[missing_nonce,{"block_id":"0x64","type":"Equals"}]}).to_string();
        let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        let gas: U256 = serde_json::from_value(response["result"].clone()).unwrap();
        assert!(
            gas >= U256::from(21_000) && gas < U256::from(22_000),
            "{gas}"
        );
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);

        let mut incomplete = request.clone();
        incomplete
            .as_object_mut()
            .unwrap()
            .remove("maxPriorityFeePerGas");
        let raw = json!({"jsonrpc":"2.0","id":3,"method":"estimateGas", "params":[incomplete,{"block_id":"0x64","type":"Equals"}]}).to_string();
        let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        if with_fallback {
            // Prove the historical client is eligible and works: only the bad
            // local request takes this path, never the complete signed request.
            assert_eq!(
                serde_json::from_value::<U256>(response["result"].clone()).unwrap(),
                U256::from(999_999)
            );
            assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
        } else {
            assert!(response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("fee payer signature recovery failed"));
        }
    }
    handle.stop().unwrap();
    handle.stopped().await;
}

#[tokio::test]
async fn upstream_forwarding_simulate_and_estimate_gas() {
    let simulate_calls = Arc::new(AtomicUsize::new(0));
    let estimate_calls = Arc::new(AtomicUsize::new(0));

    let server = jsonrpsee::server::ServerBuilder::default()
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let mut upstream = jsonrpsee::RpcModule::new((simulate_calls.clone(), estimate_calls.clone()));
    upstream
        .register_method("simulateTransactions", |_, (sim_calls, _), _| {
            sim_calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, jsonrpsee::types::ErrorObjectOwned>(leafage_evm_types::DebankSimulateResp {
                results: vec![],
                stats: leafage_evm_types::DebankSimulateStats {
                    block_num: 777,
                    block_hash: leafage_evm_types::H256::ZERO,
                    block_time: 1234,
                    success: true,
                },
            })
        })
        .unwrap();
    upstream
        .register_method("estimateGas", |_, (_, est_calls), _| {
            est_calls.fetch_add(1, Ordering::SeqCst);
            Ok::<_, jsonrpsee::types::ErrorObjectOwned>(U256::from(888_888))
        })
        .unwrap();
    let handle = server.start(upstream);

    let upstream_client = jsonrpsee::http_client::HttpClientBuilder::default()
        .build(&url)
        .unwrap();

    let db = EstimateState::default();
    let core = ApiImpl {
        db: db.clone(),
        evm_cfg: tests::review_api().evm_cfg,
        historical_client: None,
        historical_height: None,
        rpc_block_zero: None,
        upstream_client: Some(upstream_client),
        forward_simulate: true,
        forward_estimategas: true,
        hotspot_collector: None,
    };
    let module = DebankApiServer::into_rpc(Api::new(core));

    let raw_sim = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "simulateTransactions",
        "params": [[]]
    })
    .to_string();
    let (response, _) = module.raw_json_request(&raw_sim, 1).await.unwrap();
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(response["result"]["stats"]["block_num"], 777);
    assert_eq!(simulate_calls.load(Ordering::SeqCst), 1);

    let raw_est = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "estimateGas",
        "params": [{"from": Address::repeat_byte(0x11), "gas": "0xf4240"}]
    })
    .to_string();
    let (response, _) = module.raw_json_request(&raw_est, 1).await.unwrap();
    let response: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(
        serde_json::from_value::<U256>(response["result"].clone()).unwrap(),
        U256::from(888_888)
    );
    assert_eq!(estimate_calls.load(Ordering::SeqCst), 1);

    handle.stop().unwrap();
    handle.stopped().await;
}

fn t14_rpc(
    db: EstimateState,
) -> jsonrpsee::RpcModule<
    Api<TempoApiImpl<crate::api_impl::tempo::storage::TempoStorage<EstimateState>>>,
> {
    let api = Api::new(ApiImpl {
        db: crate::api_impl::tempo::storage::TempoStorage(db, 4217),
        evm_cfg: tests::review_api().evm_cfg,
        historical_client: None,
        historical_height: None,
        rpc_block_zero: None,
        upstream_client: None,
        forward_simulate: false,
        forward_estimategas: false,
        hotspot_collector: None,
    });
    let mut module = crate::EthApiServer::into_rpc(api.clone());
    module.merge(DebankApiServer::into_rpc(api)).unwrap();
    module
}

fn t14_state() -> EstimateState {
    let mut db = EstimateState::default();
    db.block.header.number = 100;
    db.block.header.timestamp = 1_796_742_000;
    db.block.header.gas_limit = 100_000_000;
    db.block.header.hash = B256::repeat_byte(0xa0);
    // On chain the precompile carries code 0xef; evm2 reads the storage of an
    // absent account as zero.
    let code = Bytecode::new_legacy(alloy::primitives::bytes!("ef"));
    db.accounts.insert(
        keccak256(leafage_evm_chains::tempo::precompile::CONFIGURABLE_ACCOUNT_ADDRESS),
        evm2::AccountInfo::new(U256::ZERO, 0, code.hash_slow(), Some(code)),
    );
    db
}

async fn call(
    module: &jsonrpsee::RpcModule<impl Send + Sync + 'static>,
    method: &str,
    params: serde_json::Value,
) -> serde_json::Value {
    let raw = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
    let (reply, _) = module.raw_json_request(&raw, 1).await.unwrap();
    serde_json::from_str(&reply).unwrap()
}

#[tokio::test]
async fn t14_commitment_reads_the_projected_row_of_the_selected_state() {
    use alloy::sol_types::SolCall;
    use leafage_evm_chains::tempo::commitment::NAMESPACE;
    alloy::sol! {
        interface Shim {
            function onERC721Received(address operator, address from, uint256 tokenId, bytes data) external returns (bytes4);
        }
    }
    let account = Address::repeat_byte(0x45);
    let code = Bytecode::new_legacy(alloy::primitives::bytes!("ef"));
    let data = Shim::onERC721ReceivedCall {
        operator: Address::ZERO,
        from: Address::ZERO,
        tokenId: Default::default(),
        data: Default::default(),
    }
    .abi_encode();
    let magic = Shim::onERC721ReceivedCall::abi_encode_returns(
        &Shim::onERC721ReceivedCall::SELECTOR.into(),
    );
    for (timestamp, projected, active) in [
        (1_796_741_999u64, true, false),
        (1_796_742_000, false, false),
        (1_796_742_000, true, true),
    ] {
        let mut db = t14_state();
        db.block.header.timestamp = timestamp;
        db.accounts.insert(
            keccak256(account),
            evm2::AccountInfo::new(U256::ZERO, 1, code.hash_slow(), Some(code.clone())),
        );
        if projected {
            db.storage
                .insert((NAMESPACE, keccak256(account)), U256::from(91));
        }
        let module = t14_rpc(db);
        let request = json!({"from": Address::repeat_byte(0xc1), "to": account, "gas": "0x989680",
            "data": alloy::primitives::Bytes::from(data.clone())});
        let reply = call(&module, "eth_call", json!([request, "0x64"])).await;
        if active {
            assert_eq!(
                reply["result"],
                json!(alloy::primitives::Bytes::from(magic.clone())),
                "{reply}"
            );
        } else {
            assert!(
                reply.get("error").is_some(),
                "{timestamp} {projected}: {reply}"
            );
        }
    }
}

#[tokio::test]
async fn t14_unspecified_fee_payer_reserves_cold_access_within_the_request_gas_limit() {
    let caller = Address::repeat_byte(0x11);
    let mut db = t14_state();
    db.accounts.insert(
        keccak256(caller),
        evm2::AccountInfo {
            nonce: 1,
            ..Default::default()
        },
    );
    let module = t14_rpc(db);
    let marker = json!(Signature::new(U256::ZERO, U256::ZERO, false));
    let estimate = |cap: u64, sponsored: bool, overrides: serde_json::Value| {
        let module = &module;
        let marker = marker.clone();
        async move {
            let mut request = json!({
                "from": caller, "to": Address::repeat_byte(0x44), "gas": format!("0x{cap:x}")
            });
            if sponsored {
                request["feePayerSignature"] = marker;
            }
            call(module, "estimateGas", json!([request, null, overrides])).await
        }
    };

    let plain = estimate(21_000, false, json!(null)).await;
    assert_eq!(plain["result"], json!("0x5208"), "{plain}");
    let sponsored = estimate(23_600, true, json!(null)).await;
    assert_eq!(sponsored["result"], json!("0x5c30"), "{sponsored}");
    let insufficient = estimate(23_599, true, json!(null)).await;
    assert!(insufficient.get("error").is_some(), "{insufficient}");
    // Before T14 the marker is an ordinary, unrecoverable signature.
    let pre = estimate(
        23_600,
        true,
        json!({"time": format!("0x{:x}", 1_796_741_999u64)}),
    )
    .await;
    assert!(
        pre["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fee payer signature recovery failed"),
        "{pre}"
    );
    // Only estimation interprets the marker.
    let request = json!({"from": caller, "to": Address::repeat_byte(0x44), "gas": "0x5c30",
        "feePayerSignature": marker});
    let reply = call(&module, "eth_call", json!([request, "0x64"])).await;
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fee payer signature recovery failed"),
        "{reply}"
    );
}

#[tokio::test]
async fn t14_simulation_puts_registration_events_on_the_root_trace() {
    use super::signed_request_tests::{t14_registered_request, t14_rotation};
    use leafage_evm_chains::tempo::precompile::CONFIGURABLE_ACCOUNT_ADDRESS;
    let mut db = t14_state();
    let event_contract = Address::repeat_byte(0x84);
    // LOG0, then revert if calldata is nonempty.
    let emit = Bytecode::new_legacy(alloy::primitives::bytes!("5f5fa03615600b575f5ffd5b00"));
    db.accounts.insert(
        keccak256(event_contract),
        evm2::AccountInfo::new(U256::ZERO, 1, emit.hash_slow(), Some(emit)),
    );
    let module = t14_rpc(db);
    let (_, _, args) = t14_registered_request(&Default::default());
    let mut rotate = args.clone();
    rotate["to"] = json!(CONFIGURABLE_ACCOUNT_ADDRESS);
    rotate["data"] = json!(t14_rotation(Address::repeat_byte(0x42)));
    let mut emitting = args.clone();
    emitting["to"] = json!(event_contract);
    let mut reverted = emitting.clone();
    reverted["data"] = json!("0x01");
    let topic = keccak256(
        "ConfigurableAccountConfigUpdated(address,bytes32,uint64,uint8,(address,uint8)[])",
    );
    // The second event of `rotate` is emitted by its call frame, unlike the registration.
    for (request, count, success) in [
        (args, 1, true),
        (rotate, 2, true),
        (emitting, 2, true),
        (reverted, 1, false),
    ] {
        let reply = call(&module, "simulateTransactions", json!([[request]])).await;
        let result = &reply["result"]["results"][0];
        assert_eq!(result["code"] == 0, success, "{reply}");
        let root = &result["traces"][0]["id"];
        let events = result["events"].as_array().unwrap();
        assert_eq!(events.len(), count, "{reply}");
        assert_eq!(events[0]["selector"], json!(topic));
        assert_eq!(&events[0]["parent_trace_id"], root);
        assert_eq!(events[0]["pos_in_parent_trace"], 0);
        if count == 2 {
            assert_ne!(&events[1]["parent_trace_id"], root);
        }
    }
}
