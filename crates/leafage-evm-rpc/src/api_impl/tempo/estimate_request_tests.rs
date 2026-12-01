use super::super::{guard::test_rpc, storage::TempoStorage};
use super::*;
use crate::{api_impl::core::Api, DebankApiServer};
use alloy::primitives::{address, keccak256, Address, Signature, B256, U256};
use leafage_evm_chains::tempo::{fee_payer as fp, precompile::storage_types::StorageKey};
use leafage_evm_storage::{BlockContext, BlockIndex, EvmStorageRead, StateDB};
use leafage_evm_types::{BlockId, BlockStorageDiff, Bytecode};
use serde_json::json;
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

// The writer's reserved storage group is already hashed.
const NAMESPACE: B256 =
    alloy::primitives::b256!("de7e27a0a8132a7c551124b7eaf55fb0f35392f3b4bdfbd5f93d218b207e38e8");

#[derive(Clone, Debug, Default)]
pub(super) struct EstimateState {
    block: BlockInfo,
    field_reads: Arc<AtomicUsize>,
    reject_hash_lookup: bool,
    accounts: HashMap<B256, revm::state::AccountInfo>,
    storage: HashMap<(B256, B256), U256>,
}

impl EstimateState {
    fn certified(mut self) -> (tempfile::NamedTempFile, TempoStorage<Self>) {
        let manifest = tempfile::NamedTempFile::new().unwrap();
        self.block.header.hash = B256::repeat_byte(0xa0);
        let commitments: std::collections::BTreeMap<_, B256> = self
            .storage
            .iter()
            .filter(|((address, _), value)| *address == NAMESPACE && !value.is_zero())
            .map(|((_, slot), value)| (*slot, (*value).into()))
            .collect();
        let anchor = json!({"chain_id":4217, "block_number":self.block.header.number,
            "block_hash":self.block.header.hash, "state_root":self.block.header.state_root,
            "stream_version":"fixture", "projection_version":1, "namespace":NAMESPACE,
            "commitments":commitments});
        std::fs::write(manifest.path(), serde_json::to_vec(&anchor).unwrap()).unwrap();
        let db = TempoStorage::fixture(self, Some(manifest.path().into()));
        (manifest, db)
    }
}

impl StateDB for EstimateState {
    type Error = Infallible;
    fn basic(&self, address: B256) -> Result<Option<revm::state::AccountInfo>, Self::Error> {
        Ok(self.accounts.get(&address).cloned())
    }
    fn code_by_hash(&self, _: B256) -> Result<Bytecode, Self::Error> {
        Ok(Bytecode::default())
    }
    fn storage(&self, address: B256, key: B256) -> Result<U256, Self::Error> {
        if address == NAMESPACE {
            self.field_reads.fetch_add(1, Ordering::SeqCst);
        }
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
impl EvmStorageRead for EstimateState {
    type Error = Infallible;
    type StateDB = Self;
    fn state_at(&self, id: BlockId) -> Result<Option<Self>, Self::Error> {
        if self.reject_hash_lookup && matches!(id, BlockId::Hash(_)) {
            return Ok(None);
        }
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
                db: super::super::storage::TempoStorage::open(4217, db),
                evm_cfg: tests::review_api().evm_cfg,
                historical_client: None,
                historical_height: None,
                rpc_block_zero: None,
                upstream_client: None,
                forward_simulate: false,
                forward_estimategas: false,
                token_collector: None,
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
        revm::state::AccountInfo {
            nonce: 7,
            ..Default::default()
        },
    );
    let marker = Bytecode::new_legacy(alloy::primitives::bytes!("ef"));
    db.accounts.insert(
        keccak256(token),
        revm::state::AccountInfo::new(U256::ZERO, 1, marker.hash_slow(), marker),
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
            db: super::super::storage::TempoStorage::open(4217, db.clone()),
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
            token_collector: None,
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

// In a disposable source copy set projection::NAMESPACE to keccak256([0x11; 20]),
// then run this test with cargo test -p leafage-evm-rpc --lib routed_collision -- --ignored.
#[tokio::test]
#[ignore = "requires a test namespace with a known address preimage"]
async fn routed_collision_is_rejected_before_historical_or_upstream_rpc() {
    use crate::api_impl::tempo::projection;

    let collision = Address::repeat_byte(0x11);
    assert_eq!(keccak256(collision), projection::NAMESPACE);
    let calls = Arc::new(AtomicUsize::new(0));
    let server = jsonrpsee::server::ServerBuilder::default()
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let client = jsonrpsee::http_client::HttpClientBuilder::default()
        .build(format!("http://{}", server.local_addr().unwrap()))
        .unwrap();
    let mut peer = jsonrpsee::RpcModule::new(calls.clone());
    let methods = ["contractMultiCall", "simulateTransactions", "estimateGas"];
    for method in methods {
        peer.register_method(method, |_, hits, _| {
            hits.fetch_add(1, Ordering::SeqCst);
            "unexpected request"
        })
        .unwrap();
    }
    let server = server.start(peer);

    for forward in [false, true] {
        let mut core = tests::review_api();
        let mut state = EstimateState::default();
        state.block.header.number = 100;
        core.db = TempoStorage::fixture(state, None);
        core.historical_client = Some(client.clone());
        core.historical_height = Some(101);
        core.upstream_client = Some(client.clone());
        core.forward_simulate = forward;
        core.forward_estimategas = forward;
        let rpc = test_rpc(Api::new(core));
        let block = json!({"block_id": "0x64", "type": "Equals"});
        let tx = json!({"from": collision, "to": Address::repeat_byte(0x22)});
        for method in methods {
            let request = if method == "estimateGas" {
                tx.clone()
            } else {
                json!([tx])
            };
            let raw = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":[request, block]});
            let (reply, _) = rpc.raw_json_request(&raw.to_string(), 1).await.unwrap();
            let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
            assert_eq!(
                reply["error"],
                json!({"code":-39005, "message":"TEMPO_PROJECTION_NAMESPACE_COLLISION"}),
                "{method} forward={forward}: {reply}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "{method} forward={forward}"
            );
        }
    }
    server.stop().unwrap();
    server.stopped().await;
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
        db: super::super::storage::TempoStorage::open(4217, db.clone()),
        evm_cfg: tests::review_api().evm_cfg,
        historical_client: None,
        historical_height: None,
        rpc_block_zero: None,
        upstream_client: Some(upstream_client),
        forward_simulate: true,
        forward_estimategas: true,
        token_collector: None,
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

#[tokio::test]
async fn t14_simulation_rpc_orders_handler_and_frame_events() {
    use super::signed_request_tests::{t14_registered_request, t14_rotation};
    use leafage_evm_chains::tempo::precompile::CONFIGURABLE_ACCOUNT_ADDRESS;
    use revm::database::InMemoryDB;
    let mut db = EstimateState::default();
    db.block.header.number = 100;
    db.block.header.timestamp = 1_796_742_000;
    db.block.header.gas_limit = 100_000_000;
    let event_contract = Address::repeat_byte(0x84);
    // Emit LOG0 and revert if calldata is nonempty.
    let emit = Bytecode::new_legacy(alloy::primitives::bytes!("5f5fa03615600b575f5ffd5b00"));
    let catcher = Address::repeat_byte(0x85);
    let quiet_revert = Address::repeat_byte(0x86);
    let mut calls = Vec::new();
    for size in [1u8, 0] {
        calls.extend_from_slice(&[0x5f, 0x5f, 0x60, size, 0x5f, 0x5f, 0x73]);
        calls.extend_from_slice(event_contract.as_slice());
        calls.extend_from_slice(&[0x5a, 0xf1, 0x50]);
    }
    calls.push(0);
    for (address, code) in [
        (event_contract, emit),
        (catcher, Bytecode::new_legacy(calls.into())),
        (
            quiet_revert,
            Bytecode::new_legacy(alloy::primitives::bytes!("5f5ffd")),
        ),
    ] {
        db.accounts.insert(
            keccak256(address),
            revm::state::AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
        );
    }
    let (_manifest, db) = db.certified();
    let module = test_rpc(Api::new(ApiImpl {
        db,
        evm_cfg: tests::review_api().evm_cfg,
        historical_client: None,
        historical_height: None,
        rpc_block_zero: None,
        upstream_client: None,
        forward_simulate: false,
        forward_estimategas: false,
        token_collector: None,
    }));
    let (_, _, args) = t14_registered_request(&InMemoryDB::default());
    let mut rotate = args.clone();
    rotate["to"] = json!(CONFIGURABLE_ACCOUNT_ADDRESS);
    rotate["data"] = json!(t14_rotation(Address::repeat_byte(0x42)));
    let mut reverted = args.clone();
    reverted["to"] = json!(event_contract);
    reverted["data"] = json!("0x01");
    let mut no_log = args.clone();
    no_log["to"] = json!(quiet_revert);
    let mut caught = args.clone();
    caught["to"] = json!(catcher);
    let topic = keccak256(
        "ConfigurableAccountConfigUpdated(address,bytes32,uint64,uint8,(address,uint8)[])",
    );
    for (request, count, fails) in [
        (args, 1, false),
        (rotate, 2, false),
        (reverted, 2, true),
        (no_log, 1, true),
        (caught, 2, false),
    ] {
        let raw =
            json!({"jsonrpc":"2.0","id":1,"method":"simulateTransactions","params":[[request]]})
                .to_string();
        let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_none(), "{response}");
        let result = &response["result"]["results"][0];
        if fails {
            assert_ne!(result["code"], 0, "{response}");
            assert!(result["events"].as_array().unwrap().is_empty());
            let events = result["error_events"].as_array().unwrap();
            assert_eq!(events.len(), count, "{response}");
            let root = &result["error_traces"][0]["id"];
            if count == 1 {
                assert_eq!(events[0]["selector"], json!(topic));
                assert_eq!(&events[0]["parent_trace_id"], root);
                continue;
            }
            assert_eq!(events[0]["contract_id"], json!(event_contract));
            assert_ne!(&events[0]["parent_trace_id"], root);
            assert_eq!(events[1]["selector"], json!(topic));
            assert_eq!(&events[1]["parent_trace_id"], root);
            assert_eq!(events[0]["idx"], 0);
            assert_eq!(events[1]["idx"], 0);
        } else {
            assert_eq!(result["code"], 0, "{response}");
            let events = result["events"].as_array().unwrap();
            assert_eq!(events.len(), count, "{response}");
            let root = &result["traces"][0]["id"];
            assert_eq!(events[0]["selector"], json!(topic));
            assert_eq!(events[0]["idx"], 0);
            assert_eq!(&events[0]["parent_trace_id"], root);
            if count == 2 {
                if events[1]["contract_id"] == json!(event_contract) {
                    let errors = result["error_events"].as_array().unwrap();
                    assert_eq!(errors.len(), 1);
                    assert_eq!(errors[0]["contract_id"], events[1]["contract_id"]);
                    assert_eq!(errors[0]["selector"], events[1]["selector"]);
                    assert_ne!(errors[0]["parent_trace_id"], events[1]["parent_trace_id"]);
                    assert_eq!(errors[0]["idx"], 1);
                } else {
                    assert_eq!(events[1]["selector"], json!(topic));
                }
                assert_eq!(events[1]["idx"], 1);
                assert_ne!(&events[1]["parent_trace_id"], root);
                assert_ne!(events[0]["id"], events[1]["id"]);
            }
        }
    }
}

#[test]
fn plain_tempo_builder_state_cannot_supply_postfork_commitments() {
    use leafage_evm_chains::tempo::commitment;

    let account = Address::repeat_byte(0x11);
    let fork = 1_796_742_000;
    for timestamp in [fork - 1, fork] {
        let mut state = EstimateState::default();
        state.block.header.timestamp = timestamp;
        state
            .storage
            .insert((NAMESPACE, keccak256(account)), U256::from(91));
        let mut core = tests::review_api();
        let header = state.block.header.clone();
        core.db = TempoStorage::fixture(state, None);
        let request = Api::new(core).execution();
        request.inner.db.state_at(Default::default()).unwrap();
        assert!(request.inner.db.accounts().unwrap().select_block(&header));
        let _scope = request.inner.db.accounts().unwrap().enter();
        let result = commitment::read(account);
        if timestamp == fork {
            assert!(result
                .unwrap_err()
                .contains("TEMPO_PROJECTION_DATA_UNAVAILABLE"));
        } else {
            assert_eq!(result.unwrap(), B256::ZERO);
        }
    }
}

#[test]
fn projection_version_is_pinned_across_workers_on_each_request() -> anyhow::Result<()> {
    use leafage_evm_chains::tempo::commitment;

    let owner = Address::repeat_byte(0x11);
    let hash = B256::repeat_byte(0xa0);
    let value = B256::with_last_byte(91);
    let mut state = EstimateState::default();
    state.block.header.hash = hash;
    state.block.header.timestamp = 1_796_742_000;
    state
        .storage
        .insert((NAMESPACE, keccak256(owner)), U256::from(91));
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("coverage.json");
    let mut anchor = json!({
        "chain_id":4217, "block_number":0, "block_hash":hash, "state_root":state.block.header.state_root,
        "stream_version":"t14", "projection_version":1, "namespace":NAMESPACE,
        "commitments":{(keccak256(owner).to_string()):value}
    });
    std::fs::write(&path, serde_json::to_vec(&anchor)?)?;
    let mut core = tests::review_api();
    let header = state.block.header.clone();
    let reads = state.field_reads.clone();
    core.db = TempoStorage::fixture(state, Some(path.clone()));
    let api = Api::new(core);
    let request = api.execution();
    request.inner.db.state_at(Default::default())?;
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let storage = request.inner.db.accounts().unwrap();
    assert!(storage.select_block(&header));
    let mut newer = header.clone();
    newer.hash = B256::repeat_byte(0xa1);
    assert!(!storage.select_block(&newer));
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let _parent = storage.enter();
    assert_eq!(commitment::read(owner).unwrap(), value);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let simulated = B256::with_last_byte(92);
    commitment::write(owner, simulated).unwrap();
    anchor["commitments"] = json!({});
    let next = dir.path().join("next");
    std::fs::write(&next, serde_json::to_vec(&anchor)?)?;
    std::fs::rename(next, path)?;
    std::thread::scope(|threads| {
        let worker = request.clone();
        threads.spawn(move || {
            let _scope = worker.inner.db.accounts().unwrap().enter();
            assert_eq!(commitment::read(owner).unwrap(), value);
            commitment::write(owner, B256::ZERO).unwrap();
        });
        threads.spawn(|| {
            let fresh = api.execution();
            fresh.inner.db.state_at(Default::default()).unwrap();
            assert!(fresh.inner.db.accounts().unwrap().select_block(&header));
            let _scope = fresh.inner.db.accounts().unwrap().enter();
            assert!(commitment::read(owner)
                .unwrap_err()
                .contains("TEMPO_PROJECTION_DATA_UNAVAILABLE"));
        });
    });
    assert_eq!(commitment::read(owner).unwrap(), simulated);
    Ok(())
}

#[tokio::test]
async fn t14_unspecified_fee_payer_reserves_cold_access_within_the_request_gas_limit() {
    let caller = Address::repeat_byte(0x11);
    let mut core = tests::review_api();
    let mut state = EstimateState::default();
    // Snapshot backends can serve latest without supporting a second lookup by hash.
    state.reject_hash_lookup = true;
    state.block.header.timestamp = 1_796_742_000;
    state.block.header.gas_limit = 100_000_000;
    state.accounts.insert(
        keccak256(caller),
        revm::state::AccountInfo {
            nonce: 1,
            ..Default::default()
        },
    );
    let (_manifest, db) = state.certified();
    core.db = db;
    let server = jsonrpsee::server::ServerBuilder::default()
        .build("127.0.0.1:0")
        .await
        .unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let mut historical = jsonrpsee::RpcModule::new(());
    historical
        .register_method("estimateGas", |params, _, _| {
            let args: Vec<serde_json::Value> = params.parse()?;
            assert_eq!(args[0]["gas"], "0x5c2f");
            assert_eq!(
                args[0]["feePayerSignature"],
                json!(Signature::new(U256::ZERO, U256::ZERO, false))
            );
            Ok::<_, jsonrpsee::types::ErrorObjectOwned>(U256::from(777))
        })
        .unwrap();
    let server = server.start(historical);
    core.historical_client = Some(
        jsonrpsee::http_client::HttpClientBuilder::default()
            .build(url)
            .unwrap(),
    );
    core.historical_height = Some(100);
    let module = test_rpc(Api::new(core));
    let estimate = |cap: u64, sponsored: bool| {
        let module = &module;
        async move {
            let mut request = json!({
                "from": caller, "to": Address::repeat_byte(0x44), "gas": format!("0x{cap:x}")
            });
            if sponsored {
                request["feePayerSignature"] = json!(Signature::new(U256::ZERO, U256::ZERO, false));
            }
            let raw = json!({"jsonrpc":"2.0","id":1,"method":"estimateGas","params":[request]});
            let (reply, _) = module.raw_json_request(&raw.to_string(), 1).await.unwrap();
            serde_json::from_str::<serde_json::Value>(&reply).unwrap()
        }
    };

    let plain = estimate(21_000, false).await;
    assert_eq!(plain["result"], json!("0x5208"), "{plain}");
    let sponsored = estimate(23_600, true).await;
    assert_eq!(sponsored["result"], json!("0x5c30"), "{sponsored}");
    // The effective timestamp can switch off the reservation for a historical simulation.
    let raw = json!({"jsonrpc":"2.0","id":1,"method":"estimateGas","params":[
        {"from":caller, "to":Address::repeat_byte(0x44), "gas":"0x5c30",
         "feePayerSignature":Signature::new(U256::ZERO,U256::ZERO,false)},
        null, {"time": format!("0x{:x}", 1_796_741_999u64)}
    ]});
    let (reply, _) = module.raw_json_request(&raw.to_string(), 1).await.unwrap();
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert!(reply["error"]["message"].as_str().unwrap().contains("fee payer signature recovery failed"), "{reply}");
    let insufficient = estimate(23_599, true).await;
    assert!(insufficient.get("error").is_some(), "{insufficient}");

    // The same locally insufficient request with a historical selector must be forwarded
    // with its original gas cap and marker, and return the remote estimate verbatim.
    let raw = json!({"jsonrpc":"2.0","id":1,"method":"estimateGas","params":[
        {"from": caller, "to": Address::repeat_byte(0x44), "gas":"0x5c2f",
         "feePayerSignature":Signature::new(U256::ZERO,U256::ZERO,false)},
        {"block_id":"0x0","type":"Equals"}
    ]});
    let (reply, _) = module.raw_json_request(&raw.to_string(), 1).await.unwrap();
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["result"], json!("0x309"), "{reply}");
    server.stop().unwrap();
}

#[tokio::test]
async fn ethereum_rpc_with_tempo_chain_id_preserves_estimate_events_and_block_fields() {
    use crate::api_impl::api_impl::NoneEvmCustomConfig;
    use alloy::primitives::bytes;
    const COVERAGE_FIELD: &str = "_leafageTempoProjectionV1";
    use leafage_evm_types::MainnetSpecId;
    use revm::state::AccountInfo;

    let sender = Address::repeat_byte(0x11);
    let target = Address::repeat_byte(0x22);
    let mut db = EstimateState::default();
    db.block.header.number = 100;
    db.block.header.timestamp = 1_796_742_000;
    db.block.header.gas_limit = 100_000_000;
    db.block
        .other
        .insert(COVERAGE_FIELD.into(), json!("upstream extension"));
    db.accounts.insert(
        keccak256(sender),
        AccountInfo::default().with_balance(U256::MAX),
    );
    let code = Bytecode::new_legacy(bytes!("60006000a000"));
    db.accounts.insert(
        keccak256(target),
        AccountInfo::new(U256::ZERO, 1, code.hash_slow(), code),
    );

    let mut cfg = revm::context::CfgEnv::new_with_spec(MainnetSpecId::CANCUN);
    cfg.chain_id = 4217;
    cfg.disable_base_fee = true;
    let api = Api::new(ApiImpl::<_, _, NoneEvmCustomConfig>::new(
        db,
        cfg,
        None,
        None,
        None,
        None,
        true,
        false,
        String::new(),
        0,
        None,
        None,
        None,
    ));
    let mut module = crate::EthApiServer::into_rpc(api.clone());
    module.merge(DebankApiServer::into_rpc(api)).unwrap();
    let call = |method: &'static str, params: serde_json::Value| {
        let module = &module;
        async move {
            let raw =
                json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params}).to_string();
            let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("error").is_none(), "{method}: {response}");
            response["result"].clone()
        }
    };
    let header = call("eth_getBlockByNumber", json!(["0x64", false])).await;
    assert_eq!(header[COVERAGE_FIELD], "upstream extension");
    let req = json!({"from":sender, "to":target, "gas":"0xf4240"});
    let mut marked = req.clone();
    marked["feePayerSignature"] = json!(Signature::new(U256::ZERO, U256::ZERO, false));
    let ctx = json!({"block_id":"0x64", "type":"Equals"});
    assert_eq!(
        call("estimateGas", json!([req, ctx])).await,
        call("estimateGas", json!([marked, ctx])).await
    );
    let simulation = call("simulateTransactions", json!([[req], ctx])).await;
    let tx = &simulation["results"][0];
    assert_eq!(tx["code"], 0, "{tx}");
    assert_eq!(tx["events"].as_array().unwrap().len(), 1);
    assert!(tx.get("error_events").is_none());
}

#[tokio::test]
async fn t14_pre_trace_reads_selected_state_and_shares_commitments_only_within_a_batch() {
    use alloy::sol_types::SolCall;
    use leafage_evm_chains::tempo::precompile::CONFIGURABLE_ACCOUNT_ADDRESS;
    use revm::database::InMemoryDB;

    alloy::sol! { function getConfigCommitment(address account) external view returns (bytes32); }
    let mut db = EstimateState::default();
    db.block.header.number = 100;
    db.block.header.timestamp = 1_796_742_000;
    db.block.header.gas_limit = 100_000_000;
    let existing = Address::repeat_byte(0x88);
    let stored = B256::repeat_byte(0x65);
    db.storage.insert(
        (NAMESPACE, keccak256(existing)),
        U256::from_be_bytes(stored.0),
    );
    let mut core = tests::review_api();
    let (_manifest, db) = db.certified();
    core.db = db;
    let module = test_rpc(Api::new(core));
    let call = |method: &'static str, request: serde_json::Value| {
        let module = &module;
        async move {
            let raw = json!({"jsonrpc":"2.0","id":1,"method":method,"params":[request, "0x64"]})
                .to_string();
            let (response, _) = module.raw_json_request(&raw, 1).await.unwrap();
            let response: serde_json::Value = serde_json::from_str(&response).unwrap();
            assert!(response.get("error").is_none(), "{method}: {response}");
            response["result"].clone()
        }
    };
    let get = |account| {
        json!({"from":Address::repeat_byte(0x11), "to":CONFIGURABLE_ACCOUNT_ADDRESS,
        "gas":"0x1e8480","data":alloy::hex::encode_prefixed(getConfigCommitmentCall {account}.abi_encode())})
    };
    let single = call("pre_traceCall", get(existing)).await;
    assert_eq!(single["returnValue"], json!(stored), "{single}");

    let (account, expected, register) =
        super::signed_request_tests::t14_registered_request(&InMemoryDB::default());
    let batch = call("pre_traceMany", json!([register, get(account)])).await;
    let results = batch.as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["error"]["code"], 0, "{batch}");
    assert_eq!(results[0]["logs"].as_array().unwrap().len(), 1, "{batch}");
    assert_eq!(results[1]["error"]["code"], 0, "{batch}");
    assert_eq!(
        results[1]["trace"][0]["result"]["output"],
        json!(expected),
        "{batch}"
    );
    let fresh = call("pre_traceCall", get(account)).await;
    assert_eq!(fresh["returnValue"], json!(B256::ZERO), "{fresh}");
}
