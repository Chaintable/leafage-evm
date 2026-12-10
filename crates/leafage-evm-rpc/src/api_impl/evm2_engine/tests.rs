//! Runs the same requests through the revm Mainnet implementation and an
//! evm2 chain with the same Ethereum rules, and compares the RPC results.

use super::{spec_id, version_from_cfg, Evm, Evm2Chain, Evm2Engine};
use crate::api::{DebankApiServer, EthApiServer, PreApiServer};
use crate::api_impl::core::{Api, ApiBase as _};
use crate::api_impl::mainnet::evm::ensure_fees;
use crate::api_impl::revm_engine::RevmEngine;
use crate::api_impl::api_impl::NoneEvmCustomConfig;
use crate::api_impl::ApiImpl;
use crate::error::{database_rpc_err, invalid_params_rpc_err};
use alloy::consensus::transaction::Recovered;
use alloy::consensus::{TxEip1559, TxEip2930, TxLegacy};
use alloy::eips::eip2930::AccessList;
use alloy::primitives::{address, keccak256, Address, Bytes, TxKind, B256, U256};
use alloy::rpc::types::state::{AccountOverride, StateOverride};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnv;
use evm2::ethereum::{ethereum_tx_registry, TxEnvelope};
use evm2::evm::{SystemTx, HISTORY_STORAGE_ADDRESS};
use evm2::precompile::PrecompileProvider;
use evm2::registry::TxRegistry;
use evm2::{BaseEvmTypes, Precompiles, TxResult};
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{
    MultiStorage, StateDBProvider, StateDBWrapper, StateTree, StateTreeConfig, StorageKind,
};
use leafage_evm_types::{
    AccountStorageDiff, Block, BlockId, BlockInfo, BlockNumberOrTag, BlockOverrides,
    BlockStorageDiff, BlockType, CallRequest, CfgEnv, DebankBlockContext, DebankErrorCode, Header,
    IndexValuePair, MainnetSpecId, NewAccount, NewCode, H256,
};
use leafage_evm_storage::EvmStorageWrite;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

type Core = ApiImpl<Arc<StateTree<MultiStorage>>, MainnetSpecId, NoneEvmCustomConfig>;

const CHAIN_ID: u64 = 1;
const GAS_CAP: u64 = 25_000_000;
const BLOCK_GAS_LIMIT: u64 = 30_000_000;
const ANCHOR: u64 = 1;
const BASE_FEE: u64 = 7;

const FUNDED: Address = address!("1100000000000000000000000000000000000011");
const POOR: Address = address!("2200000000000000000000000000000000000022");
const MAX_NONCE: Address = address!("2300000000000000000000000000000000000023");
const NOT_EXIST: Address = address!("2400000000000000000000000000000000000024");
const PRECOMPILE_LOG: Address = address!("3100000000000000000000000000000000000031");
const PRECOMPILE_VALUE_LOG: Address = address!("3200000000000000000000000000000000000032");
const CALLER_BALANCE: Address = address!("3300000000000000000000000000000000000033");
const LOOP: Address = address!("3400000000000000000000000000000000000034");
const MEMORY_OOG: Address = address!("3500000000000000000000000000000000000035");
const INVALID: Address = address!("3600000000000000000000000000000000000036");
const REVERT: Address = address!("3700000000000000000000000000000000000037");
const CODE_HASH: Address = address!("3800000000000000000000000000000000000038");
const COUNTER: Address = address!("3900000000000000000000000000000000000039");
const ENVIRONMENT: Address = address!("3a0000000000000000000000000000000000003a");
const GAS_GUARD: Address = address!("3b0000000000000000000000000000000000003b");
const NESTED: Address = address!("3c0000000000000000000000000000000000003c");
const STORAGE: Address = address!("3d0000000000000000000000000000000000003d");

/// The Ethereum rules of the revm Mainnet implementation, on evm2.
impl Evm2Chain for Core {
    type Types = BaseEvmTypes;

    fn evm_config(&self, _block_env: &BlockEnv) -> (evm2::SpecId, ExecutionConfig<BaseEvmTypes>) {
        let cfg = &self.evm_cfg().cfg;
        let spec = spec_id(cfg.spec);
        (
            spec,
            ExecutionConfig::for_spec_and_version(spec, version_from_cfg(cfg)),
        )
    }

    fn tx_registry(&self, spec: evm2::SpecId) -> TxRegistry<BaseEvmTypes, TxResult<BaseEvmTypes>> {
        ethereum_tx_registry(spec)
    }

    fn precompiles(&self, spec: evm2::SpecId) -> Box<dyn PrecompileProvider<BaseEvmTypes>> {
        Box::new(Precompiles::base(spec))
    }

    fn apply_pre_execution_changes(&self, header: &Header, evm: &mut Evm<Self>) -> RpcResult<()> {
        if spec_id(self.evm_cfg().cfg.spec) < evm2::SpecId::PRAGUE || evm.block().number.is_zero()
        {
            return Ok(());
        }
        let _ = evm
            .system_call(SystemTx::new(
            HISTORY_STORAGE_ADDRESS,
            header.parent_hash.0.into(),
        ))
        .map_err(|e| invalid_params_rpc_err(e.to_string()))?
        .commit();
        Ok(())
    }

    fn build_tx(
        &self,
        _block: &BlockInfo,
        evm: &mut Evm<Self>,
        request: CallRequest,
        _replay_index: Option<u64>,
    ) -> RpcResult<Recovered<TxEnvelope>> {
        let cfg = &self.evm_cfg().cfg;
        let basefee: u128 = evm.block().basefee.saturating_to();
        let request = request.inner;
        let fees = ensure_fees(
            request.gas_price.map(U256::from),
            request.max_fee_per_gas.map(U256::from),
            request.max_priority_fee_per_gas.map(U256::from),
            U256::from(basefee),
            request.blob_versioned_hashes.as_deref(),
            request.max_fee_per_blob_gas.map(U256::from),
            Some(U256::from(1)),
        )
        .ok_or_else(|| invalid_params_rpc_err("Invalid fee parameters"))?;
        let block_gas_limit: u64 = evm.block().gas_limit.saturating_to();
        let max_gas_limit = cfg
            .tx_gas_limit_cap
            .filter(|&cap| cap != 0)
            .unwrap_or(block_gas_limit);
        let gas_limit = request.gas.map_or(max_gas_limit, |g| g.min(max_gas_limit));
        let caller = request.from.unwrap_or_default();
        let nonce = evm
            .read_account_info(&caller)
            .map_err(|e| database_rpc_err(format!("get nonce failed: {e}")))?
            .map(|account| account.nonce)
            .unwrap_or_default();
        let chain_id = request.chain_id.unwrap_or(CHAIN_ID);
        let to = request.to.unwrap_or(TxKind::Create);
        let value = request.value.unwrap_or_default();
        let input = request.input.into_input().unwrap_or_default();
        let access_list = request.access_list.unwrap_or_default();
        let gas_price: u128 = fees.gas_price.saturating_to();
        // revm charges `min(max_fee, base_fee + priority)`, and the whole
        // max fee when there is no priority fee.
        let priority = fees
            .max_priority_fee_per_gas
            .map(|p| p.saturating_to())
            .unwrap_or(gas_price);
        let max_fee = gas_price.min(basefee.saturating_add(priority));
        if request.authorization_list.is_some() || request.blob_versioned_hashes.is_some() {
            return Err(invalid_params_rpc_err("the test chain builds no 7702 or blob transactions"));
        }
        let tx = if request.max_fee_per_gas.is_some() || request.max_priority_fee_per_gas.is_some() {
            TxEnvelope::Eip1559(TxEip1559 {
                chain_id,
                nonce,
                gas_limit,
                max_fee_per_gas: max_fee,
                max_priority_fee_per_gas: priority,
                to,
                value,
                access_list,
                input,
            })
        } else if access_list != AccessList::default() {
            TxEnvelope::Eip2930(TxEip2930 {
                chain_id,
                nonce,
                gas_price,
                gas_limit,
                to,
                value,
                access_list,
                input,
            })
        } else {
            TxEnvelope::Legacy(TxLegacy {
                chain_id: Some(chain_id),
                nonce,
                gas_price,
                gas_limit,
                to,
                value,
                input,
            })
        };
        Ok(Recovered::new_unchecked(tx, caller))
    }

    fn set_gas_limit(tx: &mut TxEnvelope, gas_limit: u64) {
        match tx {
            TxEnvelope::Legacy(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip2930(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip1559(tx) => tx.gas_limit = gas_limit,
            TxEnvelope::Eip4844(_) | TxEnvelope::Eip7702(_) => {
                unreachable!("the test chain builds no 7702 or blob transactions")
            }
        }
    }
}

struct Fixture {
    revm: Api<RevmEngine<Core>>,
    evm2: Api<Evm2Engine<Core>>,
    path: PathBuf,
    diffs: std::sync::Mutex<Vec<String>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn test_block(number: u64, hash: H256, parent_hash: H256) -> BlockInfo {
    let mut block = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    block.inner.header.hash = hash;
    block.inner.header.inner.number = number;
    block.inner.header.inner.parent_hash = parent_hash;
    block.inner.header.inner.timestamp = 1_000 + number;
    block.inner.header.inner.gas_limit = BLOCK_GAS_LIMIT;
    block.inner.header.inner.base_fee_per_gas = Some(BASE_FEE);
    block.inner.header.inner.beneficiary = Address::repeat_byte(0x77);
    block.inner.header.inner.mix_hash = H256::repeat_byte(0x44);
    block.inner.header.inner.excess_blob_gas = Some(0);
    block.inner.header.inner.blob_gas_used = Some(0);
    block
}

fn hex_code(code: &str) -> Bytes {
    alloy::primitives::hex::decode(code.replace(' ', "")).unwrap().into()
}

/// CALL(gas, 0x04, value, 0, 32, 0, 32); LOG1(0, 32, 0xaa); STOP
fn precompile_log_code(value: u8) -> Bytes {
    hex_code(&format!(
        "6020 5f 6020 5f 60{value:02x} 6004 5a f1 50 60aa 6020 5f a1 00"
    ))
}

fn contracts() -> Vec<(Address, U256, u64, Bytes)> {
    vec![
        (PRECOMPILE_LOG, U256::ZERO, 1, precompile_log_code(0)),
        (PRECOMPILE_VALUE_LOG, U256::from(1_000), 1, precompile_log_code(1)),
        // mstore(0, balance(caller)); return(0, 32)
        (CALLER_BALANCE, U256::ZERO, 1, hex_code("33 31 5f 52 6020 5f f3")),
        // jumpdest; push0; jump
        (LOOP, U256::ZERO, 1, hex_code("5b 5f 56")),
        // mload(0xffffffff)
        (MEMORY_OOG, U256::ZERO, 1, hex_code("63ffffffff 51 00")),
        (INVALID, U256::ZERO, 1, hex_code("fe")),
        // revert(0, 0)
        (REVERT, U256::ZERO, 1, hex_code("5f 5f fd")),
        // mstore(0, extcodehash(calldataload(0))); return(0, 32)
        (CODE_HASH, U256::ZERO, 1, hex_code("5f 35 3f 5f 52 6020 5f f3")),
        // sstore(0, sload(0) + 1); mstore(0, sload(0)); return(0, 32)
        (
            COUNTER,
            U256::ZERO,
            1,
            hex_code("5f 54 6001 01 80 5f 55 5f 52 6020 5f f3"),
        ),
        // NUMBER, TIMESTAMP, BASEFEE, PREVRANDAO, BLOCKHASH(NUMBER - 1)
        (
            ENVIRONMENT,
            U256::ZERO,
            1,
            hex_code("43 5f 52 42 6020 52 48 6040 52 44 6060 52 6001 43 03 40 6080 52 60a0 5f f3"),
        ),
        // revert when gas at entry is below 300000, else sstore(1, 1)
        (
            GAS_GUARD,
            U256::ZERO,
            1,
            hex_code("5a 63000493e0 90 10 6011 57 6001 6001 55 00 5b 5f 5f fd"),
        ),
        // call PRECOMPILE_LOG, then LOG1(0, 0, 0xbb)
        (
            NESTED,
            U256::ZERO,
            1,
            hex_code(&format!(
                "5f 5f 5f 5f 5f 73{} 5a f1 50 60bb 5f 5f a1 00",
                alloy::primitives::hex::encode(PRECOMPILE_LOG)
            )),
        ),
        // mstore(0, sload(calldataload(0))); return(0, 32)
        (STORAGE, U256::ZERO, 1, hex_code("5f 35 54 5f 52 6020 5f f3")),
    ]
}

static TEST_ID: AtomicU64 = AtomicU64::new(0);

fn fixture() -> Fixture {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("leafage-evm2-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();

    let mut diff = BlockStorageDiff::default();
    for (address, balance, nonce) in [
        (FUNDED, U256::ONE << 128, 0),
        (POOR, U256::ZERO, 0),
        (MAX_NONCE, U256::ONE << 128, u64::MAX),
    ] {
        diff.new_accounts.push(NewAccount {
            address: keccak256(address.as_slice()),
            balance,
            nonce,
            code_hash: H256::ZERO,
        });
    }
    for (address, balance, nonce, code) in contracts() {
        diff.new_accounts.push(NewAccount {
            address: keccak256(address.as_slice()),
            balance,
            nonce,
            code_hash: keccak256(&code),
        });
        diff.new_codes.push(NewCode {
            code_hash: keccak256(&code),
            code,
        });
    }
    diff.storage_diffs.push(AccountStorageDiff {
        address: keccak256(STORAGE.as_slice()),
        diffs: vec![IndexValuePair {
            // The storage keeps hashed slots.
            index: keccak256(H256::with_last_byte(1)),
            value: U256::from(0x99),
        }],
    });

    let db = MultiStorage::open(&path, 64, StorageKind::Rocksdb, false, false, false).unwrap();
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(
        test_block(0, H256::repeat_byte(0xaa), H256::ZERO),
        diff,
    )
    .unwrap();
    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
    tree.update_block(
        test_block(ANCHOR, H256::repeat_byte(0xbb), H256::repeat_byte(0xaa)),
        BlockStorageDiff::default(),
    )
    .unwrap();

    let mut cfg = CfgEnv::new_with_spec(MainnetSpecId::OSAKA);
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = CHAIN_ID;
    cfg.tx_gas_limit_cap = Some(GAS_CAP);
    let core = || {
        ApiImpl::new(
            tree.clone(),
            cfg.clone(),
            None,
            None,
            None,
            None,
            false,
            false,
            "evm2-test".to_string(),
            0,
            None,
            None,
            None,
        )
    };
    Fixture {
        revm: Api::revm(core()),
        evm2: Api::new(Evm2Engine(core())),
        path,
        diffs: Default::default(),
    }
}

fn anchor() -> Option<DebankBlockContext> {
    Some(DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(ANCHOR)),
        block_type: BlockType::Equals,
    })
}

fn anchor_id() -> BlockId {
    BlockId::Number(BlockNumberOrTag::Number(ANCHOR))
}

fn request(from: Address, to: Address, input: Bytes) -> CallRequest {
    CallRequest {
        inner: TransactionRequest::default()
            .from(from)
            .to(to)
            .input(TransactionInput::new(input)),
        other: Default::default(),
    }
}

fn word(address: Address) -> Bytes {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    Bytes::copy_from_slice(&word)
}

/// The result or the error code and message, as JSON. Simulations and traces
/// use a random transaction hash, which simulations also hash into every
/// trace and event id, so ids are replaced
/// by their order of first appearance; timings are dropped.
fn json<T: Serialize>(result: RpcResult<T>) -> serde_json::Value {
    fn normalize(value: &mut serde_json::Value, ids: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove("time_cost");
                for (key, value) in map.iter_mut() {
                    match (key.as_str(), value.as_str()) {
                        ("id" | "tx_id" | "parent_trace_id" | "transactionHash", Some(id)) if !id.is_empty() => {
                            let index = match ids.iter().position(|seen| seen == id) {
                                Some(index) => index,
                                None => {
                                    ids.push(id.to_string());
                                    ids.len() - 1
                                }
                            };
                            *value = serde_json::json!(format!("#{index}"));
                        }
                        _ => normalize(value, ids),
                    }
                }
            }
            serde_json::Value::Array(values) => {
                values.iter_mut().for_each(|value| normalize(value, ids))
            }
            _ => {}
        }
    }
    let mut value = match result {
        Ok(value) => serde_json::json!({ "ok": value }),
        Err(err) => serde_json::json!({ "code": err.code(), "message": err.message() }),
    };
    normalize(&mut value, &mut Vec::new());
    value
}

/// The paths where `a` and `b` differ, with both values.
fn diff(path: String, a: &serde_json::Value, b: &serde_json::Value, out: &mut Vec<String>) {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for key in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                let null = Value::Null;
                diff(
                    format!("{path}.{key}"),
                    x.get(key).unwrap_or(&null),
                    y.get(key).unwrap_or(&null),
                    out,
                );
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (x, y)) in x.iter().zip(y).enumerate() {
                diff(format!("{path}[{i}]"), x, y, out);
            }
        }
        _ if a != b && !known_difference(&path, a, b) => {
            out.push(format!("{path}: revm {a} / evm2 {b}"))
        }
        _ => {}
    }
}

/// Differences on failed executions that the evm2 engine does not hide:
/// evm2 keeps no precompile failure text, and on an exceptional halt
/// reports the whole gas limit as the frame's gas and no cost for the
/// failing step.
fn known_difference(path: &str, revm: &serde_json::Value, evm2: &serde_json::Value) -> bool {
    let (Some(revm_text), Some(evm2_text)) = (revm.as_str(), evm2.as_str()) else {
        let halt_gas = path.ends_with(".traces[0].gas_used") && evm2.as_u64() > revm.as_u64();
        let step_cost = path.contains(".structLogs[") && path.ends_with(".gasCost") && evm2 == 0;
        return halt_gas || step_cost;
    };
    revm_text.contains("PrecompileErrorWithContext(")
        && evm2_text == revm_text.split("PrecompileErrorWithContext(").next().unwrap().to_string() + "PrecompileError"
}

impl Fixture {
    /// Records where the two engines' results for `case` differ.
    fn same<T: Serialize>(
        &self,
        case: &str,
        revm: RpcResult<T>,
        evm2: RpcResult<T>,
    ) -> serde_json::Value {
        let (revm, evm2) = (json(revm), json(evm2));
        let mut out = Vec::new();
        diff(String::new(), &revm, &evm2, &mut out);
        self.diffs
            .lock()
            .unwrap()
            .extend(out.into_iter().map(|d| format!("{case}: {d}")));
        revm
    }

    fn assert_no_diffs(&self) {
        let diffs = self.diffs.lock().unwrap();
        assert!(diffs.is_empty(), "{}", diffs.join("\n"));
    }

    async fn simulate(
        &self,
        case: &str,
        requests: Vec<CallRequest>,
        overrides: Option<BlockOverrides>,
    ) -> serde_json::Value {
        self.same(
            case,
            self.revm
                .simulate_transactions(requests.clone(), anchor(), overrides.clone())
                .await,
            self.evm2
                .simulate_transactions(requests, anchor(), overrides)
                .await,
        )
    }

    async fn multicall(
        &self,
        case: &str,
        requests: Vec<CallRequest>,
        state_override: Option<StateOverride>,
        overrides: Option<BlockOverrides>,
    ) -> serde_json::Value {
        self.same(
            case,
            self.revm
                .contract_multi_call(
                    requests.clone(),
                    anchor(),
                    overrides.clone(),
                    state_override.clone(),
                    Some(false),
                    None,
                    None,
                )
                .await,
            self.evm2
                .contract_multi_call(
                    requests,
                    anchor(),
                    overrides,
                    state_override,
                    Some(false),
                    None,
                    None,
                )
                .await,
        )
    }

    async fn call(
        &self,
        case: &str,
        request: CallRequest,
        state_override: Option<StateOverride>,
        overrides: Option<BlockOverrides>,
    ) -> serde_json::Value {
        self.same(
            case,
            self.revm
                .call(
                    request.clone(),
                    anchor_id(),
                    state_override.clone(),
                    overrides.clone(),
                )
                .await,
            self.evm2
                .call(request, anchor_id(), state_override, overrides)
                .await,
        )
    }

    async fn estimate(&self, case: &str, request: CallRequest) -> serde_json::Value {
        self.same(
            case,
            self.revm.estimate_gas(request.clone(), anchor(), None).await,
            self.evm2.estimate_gas(request, anchor(), None).await,
        )
    }

    async fn traces(&self, case: &str, requests: Vec<CallRequest>) {
        self.same(
            case,
            self.revm
                .trace_many(requests.clone(), Some(anchor_id()))
                .await,
            self.evm2
                .trace_many(requests.clone(), Some(anchor_id()))
                .await,
        );
        for request in requests {
            self.same(
                case,
                self.revm.trace_call(request.clone(), Some(anchor_id())).await,
                self.evm2.trace_call(request, Some(anchor_id())).await,
            );
        }
    }
}

fn trace_count(result: &serde_json::Value, tx: usize) -> usize {
    result["ok"]["results"][tx]["traces"]
        .as_array()
        .map(Vec::len)
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn precompile_calls_match() {
    let f = fixture();
    // Value-free precompile calls stay out of the trace tree; calls with
    // value stay in it, on both engines.
    let result = f
        .simulate(
            "precompile child calls",
            vec![
                request(FUNDED, PRECOMPILE_LOG, Bytes::new()),
                request(FUNDED, PRECOMPILE_VALUE_LOG, Bytes::new()),
                request(FUNDED, NESTED, Bytes::new()),
            ],
            None,
        )
        .await;
    assert_eq!(trace_count(&result, 0), 1, "{result}");
    assert_eq!(trace_count(&result, 1), 2, "{result}");
    assert_eq!(trace_count(&result, 2), 2, "{result}");
    assert_eq!(
        result["ok"]["results"][2]["events"].as_array().unwrap().len(),
        2,
        "{result}"
    );

    let bad_pairing = request(FUNDED, address!("0000000000000000000000000000000000000008"), hex_code("01020304050607"));
    let identity = request(FUNDED, address!("0000000000000000000000000000000000000004"), hex_code("01020304"));
    f.simulate("root precompile calls", vec![identity.clone(), bad_pairing.clone()], None)
        .await;
    f.multicall("root precompile calls", vec![identity.clone(), bad_pairing.clone()], None, None)
        .await;
    f.traces(
        "precompile traces",
        vec![
            request(FUNDED, PRECOMPILE_LOG, Bytes::new()),
            request(FUNDED, NESTED, Bytes::new()),
            identity,
            bad_pairing,
        ],
    )
    .await;
    f.assert_no_diffs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caller_balance_and_fees_match() {
    let f = fixture();
    let mut requests = vec![];
    for from in [FUNDED, POOR] {
        for value in [None, Some(U256::from(5))] {
            for (gas_price, max_fee, priority) in [
                (None, None, None),
                (Some(3u128), None, None),
                (None, Some(10u128), Some(2u128)),
                (None, Some(9u128), Some(2u128)),
                (None, Some(10u128), None),
                (None, Some(3u128), Some(1u128)),
            ] {
                let mut request = request(from, CALLER_BALANCE, Bytes::new());
                request.gas = Some(100_000);
                request.value = value;
                request.gas_price = gas_price;
                request.max_fee_per_gas = max_fee;
                request.max_priority_fee_per_gas = priority;
                requests.push(request);
            }
        }
    }
    for request in &requests {
        f.simulate("caller balance", vec![request.clone()], None).await;
        f.call("caller balance", request.clone(), None, None).await;
    }
    f.multicall("caller balance", requests, None, None).await;
    f.assert_no_diffs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn halts_and_rejections_match() {
    let f = fixture();
    let mut requests = vec![
        request(FUNDED, LOOP, Bytes::new()),
        request(FUNDED, MEMORY_OOG, Bytes::new()),
        request(FUNDED, INVALID, Bytes::new()),
        request(FUNDED, REVERT, Bytes::new()),
        request(MAX_NONCE, COUNTER, Bytes::new()),
    ];
    // Below the intrinsic gas.
    let mut low = request(FUNDED, COUNTER, Bytes::new());
    low.gas = Some(20_000);
    requests.push(low);
    // Above intrinsic gas but below the EIP-7623 calldata floor.
    let mut floor = request(FUNDED, COUNTER, Bytes::from(vec![0xffu8; 2_000]));
    floor.gas = Some(60_000);
    requests.push(floor);
    // Above the cap: the request builder lowers it to the cap.
    let mut high = request(FUNDED, COUNTER, Bytes::new());
    high.gas = Some(GAS_CAP + 1);
    requests.push(high);
    // Value above the balance.
    let mut poor = request(POOR, COUNTER, Bytes::new());
    poor.value = Some(U256::from(1));
    requests.push(poor);
    let mut loop_with_gas = request(FUNDED, LOOP, Bytes::new());
    loop_with_gas.gas = Some(100_000);
    requests.push(loop_with_gas);

    for request in &requests {
        f.simulate("halts", vec![request.clone()], None).await;
        f.call("halts", request.clone(), None, None).await;
        f.estimate("halts", request.clone()).await;
    }
    f.multicall("halts", requests.clone(), None, None).await;
    // The first request loops until 25M gas is spent, which is millions of
    // struct logs.
    f.traces("halts", requests[1..].to_vec()).await;
    f.assert_no_diffs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn estimates_match() {
    let f = fixture();
    for request in [
        request(FUNDED, COUNTER, Bytes::new()),
        request(FUNDED, GAS_GUARD, Bytes::new()),
        request(FUNDED, NESTED, Bytes::new()),
        request(FUNDED, PRECOMPILE_VALUE_LOG, Bytes::new()),
        request(FUNDED, NOT_EXIST, Bytes::new()),
        {
            let mut transfer = request(FUNDED, NOT_EXIST, Bytes::new());
            transfer.value = Some(U256::from(1));
            transfer
        },
        {
            let mut priced = request(FUNDED, COUNTER, Bytes::new());
            priced.gas_price = Some(1_000_000_000);
            priced
        },
        {
            let mut capped = request(POOR, COUNTER, Bytes::new());
            capped.gas_price = Some(1);
            capped
        },
    ] {
        let result = f.estimate("estimate", request).await;
        assert!(result.get("ok").is_some() || result.get("code").is_some());
    }
    let guard = f
        .estimate("gas guard", request(FUNDED, GAS_GUARD, Bytes::new()))
        .await;
    let gas = guard["ok"].as_str().unwrap();
    assert!(u64::from_str_radix(gas.trim_start_matches("0x"), 16).unwrap() > 300_000);
    f.assert_no_diffs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_hashes_match() {
    let f = fixture();
    let requests: Vec<_> = [FUNDED, POOR, NOT_EXIST, COUNTER, CODE_HASH]
        .into_iter()
        .map(|target| request(FUNDED, CODE_HASH, word(target)))
        .collect();
    // The multicall prefetches the callers and targets in one batch.
    let mut batched = requests.clone();
    batched.extend(
        [NOT_EXIST, POOR]
            .into_iter()
            .map(|target| request(target, CODE_HASH, word(target))),
    );
    f.multicall("code hash", batched, None, None).await;
    for request in requests {
        f.call("code hash", request.clone(), None, None).await;
        f.simulate("code hash", vec![request], None).await;
    }
    f.assert_no_diffs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overrides_and_sequential_state_match() {
    let f = fixture();
    let slot = |n: u8| B256::with_last_byte(n);
    let read = |n: u8| request(FUNDED, STORAGE, Bytes::copy_from_slice(slot(n).as_slice()));
    let state = |account: AccountOverride| {
        let mut overrides = StateOverride::default();
        overrides.insert(STORAGE, account);
        Some(overrides)
    };
    let diff = AccountOverride {
        state_diff: Some([(slot(2), slot(7))].into_iter().collect()),
        ..Default::default()
    };
    let replace = AccountOverride {
        state: Some([(slot(2), slot(7))].into_iter().collect()),
        ..Default::default()
    };
    let new_code = AccountOverride {
        code: Some(hex_code("6042 5f 52 6020 5f f3")),
        balance: Some(U256::from(3)),
        nonce: Some(9),
        ..Default::default()
    };
    for (case, overrides) in [
        ("stateDiff", state(diff)),
        ("state", state(replace)),
        ("code", state(new_code)),
        (
            "empty account",
            Some(
                [(NOT_EXIST, AccountOverride::default())]
                    .into_iter()
                    .collect(),
            ),
        ),
        (
            "both",
            state(AccountOverride {
                state: Some(Default::default()),
                state_diff: Some(Default::default()),
                ..Default::default()
            }),
        ),
    ] {
        let requests = vec![read(1), read(2), request(FUNDED, CODE_HASH, word(NOT_EXIST))];
        let result = f.multicall(case, requests.clone(), overrides.clone(), None).await;
        let slot_1 = result["ok"]["results"][0]["result"].as_str().unwrap_or_default();
        match case {
            "stateDiff" => assert!(slot_1.ends_with("99"), "{result}"),
            "state" => assert!(slot_1.ends_with(&"0".repeat(64)), "{result}"),
            _ => {}
        }
        for request in requests {
            f.call(case, request, overrides.clone(), None).await;
        }
    }

    // Later transactions see the writes of earlier ones.
    let counted = f
        .simulate(
            "counter",
            vec![
                request(FUNDED, COUNTER, Bytes::new()),
                request(FUNDED, COUNTER, Bytes::new()),
            ],
            None,
        )
        .await;
    assert!(counted["ok"]["results"][1].to_string().contains("0x0000000000000000000000000000000000000000000000000000000000000002"), "{counted}");

    // Created in the first transaction, read in the second.
    // Init code: sstore(0, 0x2a); return the STORAGE reader as runtime code.
    let runtime = "5f35545f5260205ff3";
    let init = hex_code(&format!(
        "602a 5f 55 68{runtime} 5f 52 6009 6017 f3"
    ));
    let created = FUNDED.create(0);
    let mut create = request(FUNDED, Address::ZERO, init);
    create.to = Some(TxKind::Create);
    let result = f
        .simulate(
            "create then read",
            vec![
                create,
                request(FUNDED, created, Bytes::copy_from_slice(slot(0).as_slice())),
            ],
            None,
        )
        .await;
    assert!(result["ok"]["results"][1].to_string().contains("000000000000000000000000000000000000000000000000000000000000002a"), "{result}");
    f.assert_no_diffs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_overrides_match() {
    let f = fixture();
    let env = || request(FUNDED, ENVIRONMENT, Bytes::new());
    let mut hashes = BTreeMap::new();
    hashes.insert(ANCHOR + 4, B256::repeat_byte(0x5a));
    for (case, overrides) in [
        ("none", None),
        (
            "number",
            Some(BlockOverrides {
                number: Some(U256::from(ANCHOR + 5)),
                ..Default::default()
            }),
        ),
        (
            "number and hash",
            Some(BlockOverrides {
                number: Some(U256::from(ANCHOR + 5)),
                block_hash: Some(hashes.clone()),
                ..Default::default()
            }),
        ),
        (
            "time, base fee, prevrandao",
            Some(BlockOverrides {
                time: Some(5_000),
                base_fee: Some(U256::from(13)),
                random: Some(B256::repeat_byte(0x61)),
                ..Default::default()
            }),
        ),
    ] {
        f.simulate(case, vec![env(), env()], overrides.clone()).await;
        f.call(case, env(), None, overrides.clone()).await;
        f.multicall(case, vec![env()], None, overrides).await;
    }
    // EIP-2935 stores the parent hash when the block number moves.
    let history = request(
        FUNDED,
        Address::from_slice(HISTORY_STORAGE_ADDRESS.as_slice()),
        Bytes::copy_from_slice(B256::from(U256::from(ANCHOR + 4)).as_slice()),
    );
    f.simulate(
        "history contract",
        vec![history],
        Some(BlockOverrides {
            number: Some(U256::from(ANCHOR + 6)),
            ..Default::default()
        }),
    )
    .await;
    f.assert_no_diffs();
}

#[test]
fn error_codes_cover_every_oog() {
    use evm2::interpreter::InstrStop;
    for stop in [
        InstrStop::OutOfGas,
        InstrStop::MemoryOOG,
        InstrStop::MemoryLimitOOG,
        InstrStop::PrecompileOOG,
        InstrStop::InvalidOperandOOG,
        InstrStop::ReentrancySentryOOG,
    ] {
        let reason = super::convert::halt_reason(stop).unwrap();
        let halt = crate::api_impl::revm_engine::halt_info(&reason);
        assert_eq!(
            halt.debank_code,
            DebankErrorCode::GasExhausted as i32,
            "{stop:?}"
        );
        assert!(
            matches!(halt.estimate, crate::api_impl::engine::EstimateHalt::RaiseLow),
            "{stop:?}"
        );
    }
}
