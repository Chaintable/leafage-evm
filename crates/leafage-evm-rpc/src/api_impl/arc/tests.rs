use crate::api::{DebankApiServer, EthApiServer, PreApiServer};
use crate::api_impl::evm2::api_impl::ApiImpl;
use crate::api_impl::evm2::core::call_executor_test::assert_matches_transact;
use crate::api_impl::evm2::core::{Api, ChainCfg, EvmExecutor, TxSetter};
use crate::api_impl::evm2::debank::MIN_TRANSACTION_GAS;
use crate::api_impl::evm2::utils;
use alloy::eips::eip7702::Authorization;
use alloy::primitives::{address, hex, keccak256, TxKind};
use alloy::rpc::types::state::{AccountOverride, StateOverride};
use alloy::rpc::types::{TransactionInput, TransactionRequest};
use alloy::signers::{local::PrivateKeySigner, SignerSync};
use evm2::bytecode::Bytecode;
use evm2::env::BlockEnvExt;
use evm2::evm::{CacheDB, DatabaseRef, DbRef, InMemoryDB, SYSTEM_ADDRESS};
use evm2::interpreter::{op as opcode, InstrStop};
use evm2::{AccountInfo, EvmFeatures, SpecId, TxResult};
use jsonrpsee::core::RpcResult;
use leafage_evm_chains::arc::{
    ArcChainConfig, ArcEvmTypes, ARC_MAINNET_CHAIN_ID,
    ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
    ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
    ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
};
use leafage_evm_storage::{
    BlockContext, Evm2State, EvmStorageWrapper, EvmStorageWrite, MultiStorage, StateDBProvider,
    StateDBWrapper, StateTree, StateTreeConfig,
};
use leafage_evm_types::{
    block_env_from_block_evm2, AccountStorageDiff, Address, Block, BlockId, BlockInfo,
    BlockNumberOrTag, BlockOverrides, BlockStorageDiff, BlockType, Bytes, CallRequest, CfgEnv,
    DebankBlockContext, DebankErrorCode, DebankID, DebankSingleSimulateResult, IndexValuePair,
    NewAccount, NewCode, H256, U256,
};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

type ArcTestApi = Api<ApiImpl<Arc<StateTree<MultiStorage, Evm2State>>, SpecId, ArcChainConfig>>;

const ARC_RPC_GAS_CAP: u64 = 25_000_000;
const BLOCK_GAS_LIMIT: u64 = 30_000_000;
const ANCHOR_NUMBER: u64 = 1;
const ANCHOR_BASE_FEE: u64 = 3;
const ENCODED_NEXT_BASE_FEE: u64 = 7;
const OVERRIDDEN_BASE_FEE: u64 = 11;
const CALL_FROM_ADDRESS: Address = address!("1800000000000000000000000000000000000003");
const MEMO_ADDRESS: Address = address!("5294E9927c3306DcBaDb03fe70b92e01cCede505");

static TEST_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy)]
struct TestAddresses {
    funded: Address,
    native_fiat_token: Address,
    observer: Address,
    empty: Address,
    blocked: Address,
    gas_guard: Address,
    revert: Address,
    environment: Address,
    counter: Address,
    balance_reader: Address,
    account_probe: Address,
    drain_target: Address,
    beneficiary: Address,
}

struct ArcFixture {
    api: ArcTestApi,
    addresses: TestAddresses,
    path: PathBuf,
}

impl ArcFixture {
    fn close(self) {
        let path = self.path.clone();
        drop(self);
        let _ = std::fs::remove_dir_all(path);
    }
}

fn test_block(number: u64, hash: H256, parent_hash: H256, encoded_next_base_fee: u64) -> BlockInfo {
    let mut block = BlockInfo {
        inner: Block::empty(Default::default()),
        other: Default::default(),
    };
    block.inner.header.hash = hash;
    block.inner.header.inner.number = number;
    block.inner.header.inner.parent_hash = parent_hash;
    block.inner.header.inner.timestamp = 1_000 + number;
    block.inner.header.inner.gas_limit = BLOCK_GAS_LIMIT;
    block.inner.header.inner.base_fee_per_gas = Some(ANCHOR_BASE_FEE);
    block.inner.header.inner.extra_data =
        Bytes::copy_from_slice(&encoded_next_base_fee.to_be_bytes());
    block.inner.header.inner.beneficiary = Address::repeat_byte(0x77);
    block.inner.header.inner.mix_hash = H256::repeat_byte(0x44);
    block.inner.header.inner.excess_blob_gas = Some(0);
    block.inner.header.inner.blob_gas_used = Some(0);
    block
}

fn gas_guard_code(threshold: u32) -> Bytes {
    let threshold = threshold.to_be_bytes();
    Bytes::from(vec![
        // Revert when GAS at contract entry is below `threshold`.
        0x5a,
        0x63,
        threshold[0],
        threshold[1],
        threshold[2],
        threshold[3],
        0x90,
        0x10,
        0x60,
        0x0c,
        0x57,
        0x00,
        0x5b,
        0x5f,
        0x5f,
        0xfd,
    ])
}

fn environment_code() -> Bytes {
    Bytes::from_static(&[
        // Return NUMBER, BASEFEE, BLOCKHASH(0), and BLOCKHASH(1).
        0x43, 0x5f, 0x52, 0x48, 0x60, 0x20, 0x52, 0x5f, 0x40, 0x60, 0x40, 0x52, 0x60, 0x01, 0x40,
        0x60, 0x60, 0x52, 0x60, 0x80, 0x5f, 0xf3,
    ])
}

fn counter_code() -> Bytes {
    Bytes::from_static(&[
        // storage[0] += 1; return storage[0].
        0x5f, 0x54, 0x60, 0x01, 0x01, 0x80, 0x5f, 0x55, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ])
}

fn balance_reader_code() -> Bytes {
    Bytes::from_static(&[
        // return BALANCE(address(calldataload(0))).
        0x5f, 0x35, 0x31, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
    ])
}

fn account_probe_code() -> Bytes {
    Bytes::from_static(&[
        // Return BALANCE and EXTCODEHASH for address(calldataload(0)).
        opcode::PUSH0,
        opcode::CALLDATALOAD,
        opcode::DUP1,
        opcode::BALANCE,
        opcode::PUSH0,
        opcode::MSTORE,
        opcode::EXTCODEHASH,
        opcode::PUSH1,
        0x20,
        opcode::MSTORE,
        opcode::PUSH1,
        0x40,
        opcode::PUSH0,
        opcode::RETURN,
    ])
}

fn forwarding_call_code(target: Address) -> Bytes {
    let mut code = vec![
        opcode::CALLDATASIZE,
        opcode::PUSH1,
        0,
        opcode::PUSH1,
        0,
        opcode::CALLDATACOPY,
        opcode::PUSH1,
        0,
        opcode::PUSH1,
        0,
        opcode::CALLDATASIZE,
        opcode::PUSH1,
        0,
        opcode::PUSH1,
        0,
        opcode::PUSH20,
    ];
    code.extend_from_slice(target.as_slice());
    code.extend_from_slice(&[
        opcode::GAS,
        opcode::CALL,
        opcode::POP,
        opcode::RETURNDATASIZE,
        opcode::PUSH1,
        0,
        opcode::PUSH1,
        0,
        opcode::RETURNDATACOPY,
        opcode::RETURNDATASIZE,
        opcode::PUSH1,
        0,
        opcode::RETURN,
    ]);
    code.into()
}

fn call_from_input(sender: Address, target: Address, data: Bytes) -> Bytes {
    let padded_len = data.len().div_ceil(32) * 32;
    let mut encoded = Vec::with_capacity(4 + 128 + padded_len);
    encoded.extend_from_slice(&selector("callFrom(address,address,bytes)"));
    encoded.extend_from_slice(H256::left_padding_from(sender.as_slice()).as_slice());
    encoded.extend_from_slice(H256::left_padding_from(target.as_slice()).as_slice());
    encoded.extend_from_slice(&U256::from(96).to_be_bytes::<32>());
    encoded.extend_from_slice(&U256::from(data.len()).to_be_bytes::<32>());
    encoded.extend_from_slice(&data);
    encoded.resize(encoded.len() + padded_len - data.len(), 0);
    encoded.into()
}

fn native_fiat_token_code(account: Address) -> Bytes {
    let native_coin_control: Address = "0x1800000000000000000000000000000000000001"
        .parse()
        .unwrap();
    let mut input_word = [0u8; 32];
    input_word[..4].copy_from_slice(&selector("blocklist(address)"));

    let mut code = vec![0x7f];
    code.extend_from_slice(&input_word);
    code.extend_from_slice(&[0x5f, 0x52, 0x73]);
    code.extend_from_slice(account.as_slice());
    code.extend_from_slice(&[
        0x60, 0x04, 0x52, 0x60, 0x20, 0x5f, 0x60, 0x24, 0x5f, 0x5f, 0x73,
    ]);
    code.extend_from_slice(native_coin_control.as_slice());
    code.extend_from_slice(&[0x5a, 0xf1, 0x50, 0x60, 0x20, 0x5f, 0xf3]);
    code.into()
}

fn blocklist_storage_index(address: Address) -> H256 {
    let mut mapping_input = [0u8; 64];
    mapping_input[12..32].copy_from_slice(address.as_slice());
    mapping_input[63] = 2;
    keccak256(keccak256(mapping_input))
}

fn build_arc_fixture(estimate_gas_buffer: u64) -> ArcFixture {
    build_arc_fixture_with_rpc_gas_cap(estimate_gas_buffer, ARC_RPC_GAS_CAP)
}

fn build_arc_fixture_with_rpc_gas_cap(estimate_gas_buffer: u64, rpc_gas_cap: u64) -> ArcFixture {
    build_arc_fixture_with_timestamp(estimate_gas_buffer, rpc_gas_cap, 1_000 + ANCHOR_NUMBER)
}

fn build_arc_fixture_at_timestamp(estimate_gas_buffer: u64, timestamp: u64) -> ArcFixture {
    build_arc_fixture_with_timestamp(estimate_gas_buffer, ARC_RPC_GAS_CAP, timestamp)
}

fn build_arc_fixture_with_timestamp(
    estimate_gas_buffer: u64,
    rpc_gas_cap: u64,
    anchor_timestamp: u64,
) -> ArcFixture {
    let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("leafage-arc-estimate-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();

    let addresses = TestAddresses {
        funded: Address::repeat_byte(0x11),
        native_fiat_token: "0x3600000000000000000000000000000000000000"
            .parse()
            .unwrap(),
        observer: Address::repeat_byte(0x13),
        empty: Address::repeat_byte(0x22),
        blocked: Address::repeat_byte(0x33),
        gas_guard: Address::repeat_byte(0x44),
        revert: Address::repeat_byte(0x55),
        environment: Address::repeat_byte(0x66),
        counter: Address::repeat_byte(0x68),
        balance_reader: Address::repeat_byte(0x6c),
        account_probe: Address::repeat_byte(0x6d),
        drain_target: Address::repeat_byte(0x6e),
        beneficiary: Address::repeat_byte(0x77),
    };
    let native_fiat_token = native_fiat_token_code(addresses.empty);
    let native_coin_control: Address = "0x1800000000000000000000000000000000000001"
        .parse()
        .unwrap();
    let gas_guard = gas_guard_code(300_000);
    let revert = Bytes::from_static(&[0x5f, 0x5f, 0xfd]);
    let environment = environment_code();
    let counter = counter_code();
    let balance_reader = balance_reader_code();
    let account_probe = account_probe_code();
    let memo = forwarding_call_code(CALL_FROM_ADDRESS);
    let mut diff = BlockStorageDiff::default();
    for (address, balance, nonce, code_hash) in [
        (addresses.funded, U256::ONE << 128, 0, H256::ZERO),
        (
            addresses.native_fiat_token,
            U256::ONE << 128,
            0,
            keccak256(&native_fiat_token),
        ),
        (addresses.observer, U256::ONE << 128, 0, H256::ZERO),
        (
            addresses.blocked,
            U256::from(1_000_000_000u64),
            0,
            H256::ZERO,
        ),
        (native_coin_control, U256::ZERO, 1, H256::ZERO),
        (addresses.gas_guard, U256::ZERO, 1, keccak256(&gas_guard)),
        (addresses.revert, U256::ZERO, 1, keccak256(&revert)),
        (
            addresses.environment,
            U256::ZERO,
            1,
            keccak256(&environment),
        ),
        (addresses.counter, U256::ZERO, 1, keccak256(&counter)),
        (
            addresses.balance_reader,
            U256::ZERO,
            1,
            keccak256(&balance_reader),
        ),
        (
            addresses.account_probe,
            U256::ZERO,
            1,
            keccak256(&account_probe),
        ),
        (addresses.drain_target, U256::from(10), 0, H256::ZERO),
        (MEMO_ADDRESS, U256::ZERO, 1, keccak256(&memo)),
    ] {
        diff.new_accounts.push(NewAccount {
            address: keccak256(address.as_slice()),
            balance,
            nonce,
            code_hash,
        });
    }
    diff.new_codes.extend([
        NewCode {
            code_hash: keccak256(&native_fiat_token),
            code: native_fiat_token,
        },
        NewCode {
            code_hash: keccak256(&gas_guard),
            code: gas_guard,
        },
        NewCode {
            code_hash: keccak256(&revert),
            code: revert,
        },
        NewCode {
            code_hash: keccak256(&environment),
            code: environment,
        },
        NewCode {
            code_hash: keccak256(&counter),
            code: counter,
        },
        NewCode {
            code_hash: keccak256(&balance_reader),
            code: balance_reader,
        },
        NewCode {
            code_hash: keccak256(&account_probe),
            code: account_probe,
        },
        NewCode {
            code_hash: keccak256(&memo),
            code: memo,
        },
    ]);
    diff.storage_diffs.push(AccountStorageDiff {
        address: keccak256(native_coin_control.as_slice()),
        diffs: vec![IndexValuePair {
            index: blocklist_storage_index(addresses.blocked),
            value: U256::ONE,
        }],
    });

    let db = MultiStorage::open(&path, 64, false, false, false).unwrap();
    let genesis = test_block(
        0,
        H256::repeat_byte(0xaa),
        H256::ZERO,
        ENCODED_NEXT_BASE_FEE,
    );
    StateDBWrapper(
        db.db_at(BlockId::Number(BlockNumberOrTag::Latest))
            .unwrap()
            .unwrap(),
    )
    .update_block(genesis, diff)
    .unwrap();

    let tree =
        Arc::new(StateTree::new(db, StateTreeConfig::new(4, 1000, 1000, 1000, true)).unwrap());
    let mut anchor = test_block(
        ANCHOR_NUMBER,
        H256::repeat_byte(0xbb),
        H256::repeat_byte(0xaa),
        ENCODED_NEXT_BASE_FEE,
    );
    anchor.inner.header.inner.timestamp = anchor_timestamp;
    tree.update_block(anchor, BlockStorageDiff::default())
        .unwrap();

    let arc_config = ArcChainConfig::mainnet();
    let mut cfg = CfgEnv::new_with_spec(arc_config.ethereum_spec());
    cfg.disable_balance_check = true;
    cfg.disable_eip3607 = true;
    cfg.disable_block_gas_limit = true;
    cfg.disable_base_fee = true;
    cfg.chain_id = ARC_MAINNET_CHAIN_ID;
    cfg.tx_gas_limit_cap = Some(rpc_gas_cap);
    let api = Api::new(ApiImpl::new(
        tree,
        ChainCfg::from(cfg).map_spec(|_| SpecId::OSAKA),
        Some(arc_config),
        None,
        None,
        None,
        false,
        false,
        "arc-estimate-test".to_string(),
        estimate_gas_buffer,
        None,
        None,
        None,
    ));

    ArcFixture {
        api,
        addresses,
        path,
    }
}

fn anchor_context() -> Option<DebankBlockContext> {
    Some(DebankBlockContext {
        block_id: BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER)),
        block_type: BlockType::Equals,
    })
}

fn call_request(from: Address, to: Address) -> CallRequest {
    CallRequest {
        inner: TransactionRequest::default().from(from).to(to),
        other: Default::default(),
    }
}

async fn estimate(
    api: &ArcTestApi,
    request: CallRequest,
    overrides: Option<BlockOverrides>,
) -> RpcResult<U256> {
    api.estimate_gas(request, anchor_context(), overrides).await
}

fn execute_arc_estimate_probe(
    api: &ArcTestApi,
    mut request: CallRequest,
    overrides: Option<BlockOverrides>,
    gas_limit: u64,
) -> TxResult<ArcEvmTypes> {
    let state = api.debank_get_state_by_ctx_impl(anchor_context()).unwrap();
    let block = state.block_info_arc().unwrap();
    request.nonce = None;
    request.gas = Some(gas_limit);
    let mut cache_db = CacheDB::new(DbRef::new(EvmStorageWrapper::new(state)));
    let mut block_env = block_env_from_block_evm2(&block);
    if let Some(overrides) = overrides {
        utils::apply_block_overrides(
            overrides,
            &mut cache_db,
            &mut block_env,
            block.header.clone(),
        );
    }
    let mut evm = api.inner.new_evm(block_env, cache_db);
    let mut tx = api.inner.create_txn_env(&block, request, &mut evm).unwrap();
    tx.inner_mut().set_gas_estimation();
    tx.inner_mut().set_gas_limit(gas_limit);
    api.inner.transact(&mut evm, tx).unwrap()
}

fn success_output(result: TxResult<ArcEvmTypes>) -> Bytes {
    assert!(result.is_success(), "expected success, got {result:?}");
    result.output
}

fn output_words(output: &Bytes) -> Vec<U256> {
    output.chunks_exact(32).map(U256::from_be_slice).collect()
}

fn request_with_input(from: Address, to: Address, input: Bytes) -> CallRequest {
    CallRequest {
        inner: TransactionRequest::default()
            .from(from)
            .to(to)
            .input(TransactionInput::new(input)),
        other: Default::default(),
    }
}

fn selector(signature: &str) -> Bytes {
    Bytes::copy_from_slice(&keccak256(signature.as_bytes())[..4])
}

fn address_word(address: Address) -> Bytes {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(address.as_slice());
    Bytes::copy_from_slice(&word)
}

fn burn_input(from: Address, amount: U256) -> Bytes {
    let mut input = Vec::with_capacity(4 + 64);
    input.extend_from_slice(&selector("burn(address,uint256)"));
    input.extend_from_slice(&address_word(from));
    input.extend_from_slice(&amount.to_be_bytes::<32>());
    input.into()
}

fn p256_valid_input() -> Bytes {
    // Daimo P256 verifier vector, also checked into revm-precompile 32.1.0.
    hex::decode("4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e")
            .unwrap()
            .into()
}

fn root_trace_output(result: &DebankSingleSimulateResult) -> Bytes {
    result
        .traces
        .first()
        .expect("top-level trace")
        .output
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_call_uses_shared_environment_and_overrides() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let anchor = BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER));

    let historical = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(addresses.environment)
            .gas_price(ANCHOR_BASE_FEE as u128)
            // call-like semantics ignore an explicitly supplied nonce.
            .nonce(999),
        other: Default::default(),
    };
    let output = fixture
        .api
        .call(historical.clone(), anchor, None, None)
        .await
        .unwrap();
    let words = output_words(&output);
    assert_eq!(words[0], U256::from(ANCHOR_NUMBER));
    assert_eq!(words[1], U256::from(ANCHOR_BASE_FEE));
    assert_eq!(
        words[2],
        U256::from_be_slice(H256::repeat_byte(0xaa).as_slice())
    );
    assert_eq!(words[3], U256::ZERO);

    let overridden_hash = H256::repeat_byte(0xcc);
    let overrides = BlockOverrides {
        number: Some(U256::from(ANCHOR_NUMBER + 1)),
        base_fee: Some(U256::from(OVERRIDDEN_BASE_FEE)),
        block_hash: Some(BTreeMap::from([(ANCHOR_NUMBER, overridden_hash)])),
        ..Default::default()
    };
    let next_request = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(addresses.environment)
            .gas_price(OVERRIDDEN_BASE_FEE as u128),
        other: Default::default(),
    };
    let output = fixture
        .api
        .call(next_request, anchor, None, Some(overrides))
        .await
        .unwrap();
    let words = output_words(&output);
    assert_eq!(words[0], U256::from(ANCHOR_NUMBER + 1));
    assert_eq!(words[1], U256::from(OVERRIDDEN_BASE_FEE));
    assert_eq!(words[3], U256::from_be_slice(overridden_hash.as_slice()));

    let mut state_override = StateOverride::default();
    state_override.insert(
        addresses.environment,
        AccountOverride::default().with_code(Bytes::from_static(&[
            0x60, 0x2a, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3,
        ])),
    );
    let overridden = fixture
        .api
        .call(historical, anchor, Some(state_override), None)
        .await
        .unwrap();
    assert_eq!(output_words(&overridden), vec![U256::from(42)]);

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_multicalls_isolate_subcalls_and_preserve_each_fast_fail_contract() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let requests = vec![
        call_request(addresses.funded, addresses.counter),
        call_request(addresses.funded, addresses.counter),
        call_request(addresses.funded, addresses.revert),
        call_request(addresses.funded, addresses.counter),
    ];
    let anchor = BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER));

    let eth = fixture
        .api
        .multi_call(
            requests.clone(),
            anchor,
            Some(true),
            Some(false),
            Some(false),
        )
        .await
        .unwrap();
    assert_eq!(output_words(&eth.results[0].result), vec![U256::ONE]);
    assert_eq!(output_words(&eth.results[1].result), vec![U256::ONE]);
    assert_eq!(
        eth.results[2].code,
        leafage_evm_types::MultiCallErrorCode::EVMReverted as i32
    );
    assert_eq!(
        eth.results[3].code,
        leafage_evm_types::MultiCallErrorCode::EVMFastFailed as i32
    );
    assert_eq!(eth.results[3].err, eth.results[2].err);
    assert!(!eth.stats.success);

    let contract = fixture
        .api
        .contract_multi_call_impl(
            requests,
            anchor_context(),
            None,
            None,
            Some(true),
            Some(false),
            Some(false),
        )
        .await
        .unwrap();
    assert_eq!(output_words(&contract.results[0].result), vec![U256::ONE]);
    assert_eq!(output_words(&contract.results[1].result), vec![U256::ONE]);
    assert_eq!(contract.results[2].code, DebankErrorCode::EvmRevert as i32);
    assert_eq!(
        serde_json::to_value(&contract.results[3]).unwrap(),
        serde_json::to_value(&contract.results[2]).unwrap()
    );
    assert!(!contract.stats.success);

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_commits_sequential_state_without_fees_and_exact_fast_stop() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let initial_funded_balance = U256::ONE << 128;
    let transferred = U256::from(123);
    let first = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(addresses.counter)
            .value(transferred)
            .gas_limit(500_000)
            .max_fee_per_gas(5)
            .max_priority_fee_per_gas(2),
        other: Default::default(),
    };
    let second = call_request(addresses.funded, addresses.counter);
    let counter_balance = request_with_input(
        addresses.observer,
        addresses.balance_reader,
        address_word(addresses.counter),
    );
    let funded_balance = request_with_input(
        addresses.observer,
        addresses.balance_reader,
        address_word(addresses.funded),
    );
    let beneficiary_balance = request_with_input(
        addresses.observer,
        addresses.balance_reader,
        address_word(addresses.beneficiary),
    );
    let simulated = fixture
        .api
        .simulate_transactions(
            vec![
                first,
                second,
                counter_balance,
                funded_balance,
                beneficiary_balance,
            ],
            anchor_context(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(simulated.stats.block_num, ANCHOR_NUMBER);
    assert_eq!(simulated.stats.block_hash, H256::repeat_byte(0xbb));
    assert!(simulated.stats.success);
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[0])),
        vec![U256::ONE]
    );
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[1])),
        vec![U256::from(2)]
    );
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[2])),
        vec![transferred]
    );
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[3])),
        vec![initial_funded_balance - transferred]
    );
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[4])),
        vec![U256::ZERO]
    );

    let stopped = fixture
        .api
        .simulate_transactions(
            vec![
                call_request(addresses.funded, addresses.revert),
                call_request(addresses.funded, addresses.counter),
            ],
            anchor_context(),
            None,
        )
        .await
        .unwrap();
    assert!(!stopped.stats.success);
    assert_eq!(stopped.results[0].code, DebankErrorCode::EvmRevert as i32);
    assert_eq!(
        serde_json::to_value(&stopped.results[1]).unwrap(),
        serde_json::to_value(&stopped.results[0]).unwrap()
    );

    let explicit_nonce = vec![
        CallRequest {
            inner: TransactionRequest::default()
                .from(addresses.funded)
                .to(addresses.counter)
                .nonce(0),
            other: Default::default(),
        },
        CallRequest {
            inner: TransactionRequest::default()
                .from(addresses.funded)
                .to(addresses.counter)
                .nonce(0),
            other: Default::default(),
        },
    ];
    let explicit_nonce = fixture
        .api
        .simulate_transactions(explicit_nonce, anchor_context(), None)
        .await
        .unwrap();
    assert!(explicit_nonce.stats.success);
    assert_eq!(
        output_words(&root_trace_output(&explicit_nonce.results[0])),
        vec![U256::ONE]
    );
    assert_eq!(
        output_words(&root_trace_output(&explicit_nonce.results[1])),
        vec![U256::from(2)]
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_zero8_commits_drain_cleanup_and_value_recreation() {
    let fixture =
        build_arc_fixture_at_timestamp(100, ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET);
    let addresses = fixture.addresses;
    let native_coin_authority: Address = "0x1800000000000000000000000000000000000000"
        .parse()
        .unwrap();
    let drained_balance = U256::from(10);
    let recredited_balance = U256::from(17);
    let probe = || {
        request_with_input(
            addresses.observer,
            addresses.account_probe,
            address_word(addresses.drain_target),
        )
    };

    let burn = request_with_input(
        addresses.native_fiat_token,
        native_coin_authority,
        burn_input(addresses.drain_target, drained_balance),
    );
    let recredit = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(addresses.drain_target)
            .value(recredited_balance),
        other: Default::default(),
    };
    let simulated = fixture
        .api
        .simulate_transactions(
            vec![burn, probe(), recredit, probe()],
            anchor_context(),
            None,
        )
        .await
        .unwrap();

    assert!(simulated.stats.success, "{simulated:#?}");
    assert_eq!(simulated.results.len(), 4);
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[0])),
        vec![U256::ONE]
    );
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[1])),
        vec![U256::ZERO, U256::ZERO]
    );
    assert_eq!(simulated.results[2].traces[0].value, recredited_balance);
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[3])),
        vec![
            recredited_balance,
            U256::from_be_slice(keccak256([]).as_slice()),
        ]
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_activates_zero7_callfrom_and_commits_child_state() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let input = call_from_input(addresses.funded, addresses.counter, Bytes::new());
    let request = || request_with_input(addresses.funded, MEMO_ADDRESS, input.clone());

    let simulated = fixture
        .api
        .simulate_transactions(
            vec![request(), request()],
            anchor_context(),
            Some(BlockOverrides {
                time: Some(ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    assert!(simulated.stats.success, "{simulated:#?}");
    assert_eq!(simulated.results.len(), 2);
    for (index, result) in simulated.results.iter().enumerate() {
        assert_eq!(result.code, 0, "{result:#?}");
        assert!(result.events.is_empty(), "{result:#?}");
        assert_eq!(result.traces.len(), 2, "{result:#?}");

        let root = &result.traces[0];
        let child = &result.traces[1];
        assert_eq!(root.from_addr, addresses.funded);
        assert_eq!(root.to_addr, MEMO_ADDRESS);
        assert_eq!(root.input, input);
        assert_eq!(child.parent_trace_id, root.id);
        assert_eq!(child.from_addr, addresses.funded);
        assert_eq!(child.to_addr, addresses.counter);
        assert_eq!(child.pos_in_parent_trace, 0);
        assert_eq!(child.call_create_type, "call");
        assert!(result.traces.iter().all(|trace| {
            trace.from_addr != CALL_FROM_ADDRESS && trace.to_addr != CALL_FROM_ADDRESS
        }));

        let expected = U256::from(index + 1);
        assert_eq!(output_words(&child.output), vec![expected]);
        assert!(child.gas_used > 0, "{child:#?}");
        assert!(child.gas_limit > child.gas_used, "{child:#?}");
        assert_eq!(
            output_words(&root.output),
            vec![U256::ONE, U256::from(64), U256::from(32), expected]
        );
    }

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_uses_raw_immediate_callfrom_child_output_and_gas() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let child_input = Bytes::from_static(b"immediate-eoa");
    let input = call_from_input(addresses.funded, addresses.empty, child_input.clone());

    let simulated = fixture
        .api
        .simulate_transactions(
            vec![request_with_input(addresses.funded, MEMO_ADDRESS, input)],
            anchor_context(),
            Some(BlockOverrides {
                time: Some(ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET),
                ..Default::default()
            }),
        )
        .await
        .unwrap();

    assert!(simulated.stats.success, "{simulated:#?}");
    let result = &simulated.results[0];
    assert_eq!(result.traces.len(), 2, "{result:#?}");
    let child = &result.traces[1];
    assert_eq!(child.from_addr, addresses.funded);
    assert_eq!(child.to_addr, addresses.empty);
    assert_eq!(child.input, child_input);
    assert!(child.output.is_empty(), "{child:#?}");
    assert_eq!(child.gas_used, 0, "{child:#?}");
    assert!(child.gas_limit > 0, "{child:#?}");

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_pre_traces_expose_post_zero7_callfrom_as_the_logical_child() {
    let fixture =
        build_arc_fixture_at_timestamp(100, ARC_ZERO7_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET);
    let addresses = fixture.addresses;
    let child_input = Bytes::new();
    let input = call_from_input(addresses.funded, addresses.counter, child_input.clone());
    let request = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(MEMO_ADDRESS)
            .gas_limit(500_000)
            .input(TransactionInput::new(input)),
        other: Default::default(),
    };
    let anchor = Some(BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER)));

    let traced = fixture
        .api
        .trace_many(vec![request.clone()], anchor)
        .await
        .unwrap();
    assert_eq!(traced.len(), 1, "{traced:#?}");
    let result = &traced[0];
    assert_eq!(result.error.code, 0, "{result:#?}");
    assert_eq!(result.trace.len(), 2, "{result:#?}");

    let root = &result.trace[0].trace;
    let child = &result.trace[1].trace;
    let root_call = root.action.as_call().expect("root call trace");
    let child_call = child.action.as_call().expect("logical child call trace");
    assert_eq!(root_call.from, addresses.funded);
    assert_eq!(root_call.to, MEMO_ADDRESS);
    assert_eq!(child_call.from, addresses.funded);
    assert_eq!(child_call.to, addresses.counter);
    assert_eq!(child_call.input, child_input);
    assert!(result.trace.iter().all(|trace| {
        trace
            .trace
            .action
            .as_call()
            .is_none_or(|call| call.from != CALL_FROM_ADDRESS && call.to != CALL_FROM_ADDRESS)
    }));

    let child_result = child.result.as_ref().expect("logical child result");
    assert_eq!(output_words(child_result.output()), vec![U256::ONE]);
    assert_eq!(child_result.gas_used(), 22_126, "{child:#?}");
    assert_eq!(child_call.gas, 457_879, "{child:#?}");

    let geth = fixture.api.trace_call(request, anchor).await.unwrap();
    assert!(!geth.failed, "{geth:#?}");
    assert!(!geth.struct_logs.is_empty(), "{geth:#?}");

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_commits_eip7702_delegation_for_the_next_transaction() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let signer: PrivateKeySigner =
        "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412d9d780c2350c7d"
            .parse()
            .unwrap();
    let authority = signer.address();
    let authorization = Authorization {
        chain_id: U256::from(ARC_MAINNET_CHAIN_ID),
        address: addresses.counter,
        nonce: 0,
    };
    let signature = signer
        .sign_hash_sync(&authorization.signature_hash())
        .unwrap();
    let mut authorize = TransactionRequest::default()
        .from(addresses.funded)
        .to(addresses.empty)
        .gas_limit(500_000);
    authorize.authorization_list = Some(vec![authorization.into_signed(signature)]);

    let estimate_request = CallRequest {
        inner: authorize.clone(),
        other: Default::default(),
    };
    let estimated = estimate(&fixture.api, estimate_request.clone(), None)
        .await
        .unwrap();
    assert_eq!(
        estimate(&fixture.api, estimate_request, None)
            .await
            .unwrap(),
        estimated
    );
    let original_state = EvmStorageWrapper::new(
        fixture
            .api
            .debank_get_state_by_ctx_impl(anchor_context())
            .unwrap(),
    );
    assert!(original_state.get_account(&authority).unwrap().is_none());

    let simulated = fixture
        .api
        .simulate_transactions(
            vec![
                CallRequest {
                    inner: authorize,
                    other: Default::default(),
                },
                call_request(addresses.funded, authority),
            ],
            anchor_context(),
            None,
        )
        .await
        .unwrap();
    assert!(simulated.stats.success, "{simulated:#?}");
    assert_eq!(
        output_words(&root_trace_output(&simulated.results[1])),
        vec![U256::ONE]
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_uses_anchor_environment_and_plain_block_overrides() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let request = || call_request(addresses.funded, addresses.environment);

    let at_anchor = fixture
        .api
        .simulate_transactions(vec![request()], anchor_context(), None)
        .await
        .unwrap();
    let words = output_words(&root_trace_output(&at_anchor.results[0]));
    assert_eq!(at_anchor.stats.block_num, ANCHOR_NUMBER);
    assert_eq!(words[0], U256::from(ANCHOR_NUMBER));
    assert_eq!(words[1], U256::from(ANCHOR_BASE_FEE));

    let base_fee_only = fixture
        .api
        .simulate_transactions(
            vec![request()],
            anchor_context(),
            Some(BlockOverrides {
                base_fee: Some(U256::from(99)),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let words = output_words(&root_trace_output(&base_fee_only.results[0]));
    assert_eq!(words[0], U256::from(ANCHOR_NUMBER));
    assert_eq!(words[1], U256::from(99));

    for number in [ANCHOR_NUMBER + 1, ANCHOR_NUMBER + 2] {
        let overridden = fixture
            .api
            .simulate_transactions(
                vec![request()],
                anchor_context(),
                Some(BlockOverrides::default().with_number(U256::from(number))),
            )
            .await
            .unwrap();
        let words = output_words(&root_trace_output(&overridden.results[0]));
        assert_eq!(overridden.stats.block_num, ANCHOR_NUMBER);
        assert_eq!(words[0], U256::from(number));
        assert_eq!(words[1], U256::from(ANCHOR_BASE_FEE));
        assert_ne!(words[1], U256::from(ENCODED_NEXT_BASE_FEE));
    }

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_keeps_nested_zero_value_precompile_trace_and_event() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let native_coin_control: Address = "0x1800000000000000000000000000000000000001"
        .parse()
        .unwrap();

    let simulated = fixture
        .api
        .simulate_transactions(
            vec![call_request(addresses.funded, addresses.native_fiat_token)],
            anchor_context(),
            None,
        )
        .await
        .unwrap();

    assert!(simulated.stats.success, "{simulated:#?}");
    let result = &simulated.results[0];
    assert_eq!(result.code, 0, "{result:#?}");
    assert_eq!(output_words(&root_trace_output(result)), vec![U256::ONE]);
    assert_eq!(result.traces.len(), 2, "{result:#?}");

    let root = &result.traces[0];
    let precompile = &result.traces[1];
    assert_eq!(precompile.to_addr, native_coin_control);
    assert_eq!(precompile.value, U256::ZERO);
    assert_eq!(precompile.parent_trace_id, root.id);
    assert_eq!(precompile.pos_in_parent_trace, 0);

    assert_eq!(result.events.len(), 1, "{result:#?}");
    let event = &result.events[0];
    assert_eq!(event.contract_id, native_coin_control);
    assert_eq!(
        event.selector,
        keccak256("Blocklisted(address)").to_string()
    );
    assert_eq!(
        event.topics,
        vec![H256::left_padding_from(addresses.empty.as_slice()).to_string()]
    );
    assert!(event.data.is_empty());
    assert_eq!(event.parent_trace_id, precompile.id);
    assert_eq!(event.pos_in_parent_trace, 0);
    assert_eq!(event.id, event.debank_id());

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_native_transfer_events_use_the_system_emitter() {
    let fixture =
        build_arc_fixture_at_timestamp(100, ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET);
    let addresses = fixture.addresses;
    let native_coin_authority: Address = "0x1800000000000000000000000000000000000000"
        .parse()
        .unwrap();
    let transfer = |from: Address, to: Address| {
        vec![
            H256::left_padding_from(from.as_slice()).to_string(),
            H256::left_padding_from(to.as_slice()).to_string(),
        ]
    };
    let value_call = |to: Address| CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(to)
            .value(U256::from(5)),
        other: Default::default(),
    };
    let create = |init_code: Vec<u8>| {
        let mut inner = TransactionRequest::default()
            .from(addresses.funded)
            .value(U256::from(9))
            .gas_limit(200_000)
            .input(TransactionInput::new(init_code.into()));
        inner.to = Some(TxKind::Create);
        CallRequest {
            inner,
            other: Default::default(),
            ..Default::default()
        }
    };
    let created = addresses.funded.create(0);
    // Receives value from the created contract, by SELFDESTRUCT or by a nested CALL.
    let recipient = Address::repeat_byte(0x99);
    let mut selfdestruct = vec![opcode::PUSH20];
    selfdestruct.extend_from_slice(recipient.as_slice());
    selfdestruct.push(opcode::SELFDESTRUCT);
    let mut nested_call = vec![opcode::PUSH0; 4];
    nested_call.extend_from_slice(&[opcode::PUSH1, 2, opcode::PUSH20]);
    nested_call.extend_from_slice(recipient.as_slice());
    nested_call.extend_from_slice(&[opcode::GAS, opcode::CALL, opcode::POP, opcode::STOP]);
    // A value call to a precompile journals its log before the frame runs.
    let identity = Address::with_last_byte(4);

    for (request, expected) in [
        (
            value_call(addresses.empty),
            vec![transfer(addresses.funded, addresses.empty)],
        ),
        (
            value_call(addresses.counter),
            vec![transfer(addresses.funded, addresses.counter)],
        ),
        (
            value_call(identity),
            vec![transfer(addresses.funded, identity)],
        ),
        (
            create(selfdestruct),
            vec![
                transfer(addresses.funded, created),
                transfer(created, recipient),
            ],
        ),
        (
            create(nested_call),
            vec![
                transfer(addresses.funded, created),
                transfer(created, recipient),
            ],
        ),
        (
            request_with_input(
                addresses.native_fiat_token,
                native_coin_authority,
                burn_input(addresses.drain_target, U256::from(3)),
            ),
            vec![transfer(addresses.drain_target, Address::ZERO)],
        ),
    ] {
        let simulated = fixture
            .api
            .simulate_transactions(vec![request], anchor_context(), None)
            .await
            .unwrap();
        let result = &simulated.results[0];
        assert_eq!(result.code, 0, "{result:#?}");
        let events: Vec<_> = result
            .events
            .iter()
            .map(|event| {
                (
                    event.contract_id,
                    event.selector.clone(),
                    event.topics.clone(),
                )
            })
            .collect();
        let expected: Vec<_> = expected
            .into_iter()
            .map(|topics| {
                (
                    SYSTEM_ADDRESS,
                    keccak256("Transfer(address,address,uint256)").to_string(),
                    topics,
                )
            })
            .collect();
        assert_eq!(events, expected, "{result:#?}");
    }

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_simulation_returns_rpc_error_for_top_level_invalid_transaction() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let error = fixture
        .api
        .simulate_transactions(
            vec![call_request(addresses.blocked, addresses.empty)],
            anchor_context(),
            None,
        )
        .await
        .unwrap_err();

    assert_eq!(error.code(), DebankErrorCode::EvmFailed as i32);
    assert!(error.message().contains("Blocked address"));

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_normal_and_inspect_paths_share_nca_pq_and_p256_precompiles() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;
    let anchor = BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER));
    let nca: Address = "0x1800000000000000000000000000000000000000"
        .parse()
        .unwrap();
    let pq: Address = "0x1800000000000000000000000000000000000004"
        .parse()
        .unwrap();
    let p256: Address = "0x0000000000000000000000000000000000000100"
        .parse()
        .unwrap();
    let nca_request = request_with_input(addresses.funded, nca, selector("totalSupply()"));
    let p256_request = request_with_input(addresses.funded, p256, p256_valid_input());

    let nca_call = fixture
        .api
        .call(nca_request.clone(), anchor, None, None)
        .await
        .unwrap();
    let p256_call = fixture
        .api
        .call(p256_request.clone(), anchor, None, None)
        .await
        .unwrap();
    assert_eq!(output_words(&nca_call), vec![U256::ZERO]);
    assert_eq!(output_words(&p256_call), vec![U256::ONE]);

    let inspected = fixture
        .api
        .simulate_transactions(vec![nca_request, p256_request], anchor_context(), None)
        .await
        .unwrap();
    assert_eq!(root_trace_output(&inspected.results[0]), nca_call);
    assert_eq!(root_trace_output(&inspected.results[1]), p256_call);

    let malformed_pq = request_with_input(
        addresses.funded,
        pq,
        selector("verifySlhDsaSha2128s(bytes,bytes,bytes)"),
    );
    assert!(fixture
        .api
        .call(malformed_pq.clone(), anchor, None, None)
        .await
        .is_err());
    let inspected_pq = fixture
        .api
        .simulate_transactions(vec![malformed_pq], anchor_context(), None)
        .await
        .unwrap();
    assert_eq!(
        inspected_pq.results[0].code,
        DebankErrorCode::EvmRevert as i32
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_rpc_methods_execute_ed25519_from_zero9() {
    // verifyEd25519(bytes,bytes,bytes) with RFC 8032 section 7.1, TEST 2.
    let mut input = selector("verifyEd25519(bytes,bytes,bytes)").to_vec();
    for word in [0x60u64, 0xa0, 0xe0, 32] {
        input.extend_from_slice(&U256::from(word).to_be_bytes::<32>());
    }
    input.extend_from_slice(&hex!(
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
    ));
    input.extend_from_slice(&U256::ONE.to_be_bytes::<32>());
    input.extend_from_slice(&hex!(
        "7200000000000000000000000000000000000000000000000000000000000000"
    ));
    input.extend_from_slice(&U256::from(64).to_be_bytes::<32>());
    input.extend_from_slice(&hex!(
        "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
        "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
    ));
    let anchor = BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER));

    for (timestamp, expected) in [
        (ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET - 1, vec![]),
        (
            ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
            vec![U256::ONE],
        ),
    ] {
        let fixture = build_arc_fixture_at_timestamp(100, timestamp);
        let request = request_with_input(
            fixture.addresses.funded,
            address!("1800000000000000000000000000000000000006"),
            input.clone().into(),
        );
        let call = fixture
            .api
            .call(request.clone(), anchor, None, None)
            .await
            .unwrap();
        assert_eq!(output_words(&call), expected);

        let calls = fixture
            .api
            .contract_multi_call(
                vec![request.clone()],
                anchor_context(),
                None,
                None,
                Some(false),
                Some(false),
                Some(true),
            )
            .await
            .unwrap();
        assert_eq!(calls.results[0].code, 0);
        assert_eq!(output_words(&calls.results[0].result), expected);

        let simulated = fixture
            .api
            .simulate_transactions(vec![request.clone()], anchor_context(), None)
            .await
            .unwrap();
        assert_eq!(simulated.results[0].code, 0);
        let gas = simulated.results[0].gas_used;
        if !expected.is_empty() {
            assert_eq!(
                output_words(&root_trace_output(&simulated.results[0])),
                expected
            );
        }
        // The precompile call costs 25,022 gas on top of the intrinsic gas.
        assert_eq!(gas > 21_000 + 25_022, !expected.is_empty());
        assert!(estimate(&fixture.api, request, None).await.unwrap() >= U256::from(gas));
        fixture.close();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_rpc_calls_do_not_reserve_business_funds() {
    let fixture =
        build_arc_fixture_at_timestamp(100, ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET);
    let addresses = fixture.addresses;
    let nca = address!("1800000000000000000000000000000000000000");
    let balance: U256 = U256::ONE << 128;
    // Keep allowance within u64 while testing the real native-coin transfer.
    let price = 1u128 << 80;
    for affordable_gas in [200_000u64, 5] {
        let amount = balance - U256::from(price) * U256::from(affordable_gas);
        let mut input = selector("transfer(address,address,uint256)").to_vec();
        input.extend_from_slice(&address_word(addresses.native_fiat_token));
        input.extend_from_slice(&address_word(addresses.empty));
        input.extend_from_slice(&amount.to_be_bytes::<32>());
        let mut request = request_with_input(addresses.native_fiat_token, nca, input.into());
        request.gas_price = Some(price);

        let anchor = BlockId::Number(BlockNumberOrTag::Number(ANCHOR_NUMBER));
        fixture
            .api
            .call(request.clone(), anchor, None, None)
            .await
            .unwrap();
        let mut zero_price = request.clone();
        zero_price.gas_price = Some(0);
        let expected = estimate(&fixture.api, zero_price, None).await.unwrap();
        for _ in 0..4 {
            let (estimated, calls, simulated) = tokio::join!(
                estimate(&fixture.api, request.clone(), None),
                fixture.api.contract_multi_call(
                    vec![request.clone()],
                    anchor_context(),
                    None,
                    None,
                    Some(false),
                    Some(false),
                    Some(true),
                ),
                fixture
                    .api
                    .simulate_transactions(vec![request.clone()], anchor_context(), None),
            );
            assert_eq!(
                estimated.unwrap(),
                expected,
                "affordable gas: {affordable_gas}"
            );
            assert_eq!(calls.unwrap().results[0].code, 0);
            assert_eq!(simulated.unwrap().results[0].code, 0);
        }
        let gas: u64 = expected.try_into().unwrap();
        assert!(gas < 200_000);
        let normal = execute_arc_estimate_probe(&fixture.api, request.clone(), None, gas);
        assert!(normal.is_success());
        request.gas = Some(gas);
        let calls = fixture
            .api
            .contract_multi_call(
                vec![request.clone()],
                anchor_context(),
                None,
                None,
                Some(false),
                Some(false),
                Some(true),
            )
            .await
            .unwrap();
        assert_eq!(calls.results[0].code, 0);
        assert_eq!(
            calls.results[0].gas_used,
            i64::try_from(normal.tx_gas_used()).unwrap()
        );
        let simulated = fixture
            .api
            .simulate_transactions(vec![request], anchor_context(), None)
            .await
            .unwrap();
        assert_eq!(simulated.results[0].code, 0);
        assert_eq!(simulated.results[0].gas_used, normal.tx_gas_used());
    }
    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_estimate_fee_mode_preserves_prices_and_discards_refund_state() {
    let fixture = build_arc_fixture(100);
    let caller = fixture.addresses.funded;
    let target = fixture.addresses.counter;
    let balance = U256::from(10_000_000);
    let mut db = InMemoryDB::default();
    db.insert_account_info(
        &caller,
        AccountInfo {
            balance,
            nonce: 4,
            ..Default::default()
        },
    );
    // Return GASPRICE, BASEFEE, caller balance, CALLVALUE, original storage and
    // original transient storage. Clear slot 0 to earn a refund, then TSTORE.
    let code = Bytecode::new_raw(Bytes::from_static(&[
        0x3a, 0x5f, 0x52, 0x48, 0x60, 0x20, 0x52, 0x33, 0x31, 0x60, 0x40, 0x52, 0x34, 0x60, 0x60,
        0x52, 0x5f, 0x54, 0x60, 0x80, 0x52, 0x5f, 0x5f, 0x55, 0x5f, 0x5c, 0x60, 0xa0, 0x52, 0x60,
        0x01, 0x5f, 0x5d, 0x60, 0xc0, 0x5f, 0xf3,
    ]));
    db.insert_account_info(
        &target,
        AccountInfo {
            code_hash: code.hash_slow(),
            code: Some(code),
            nonce: 1,
            ..Default::default()
        },
    );
    db.insert_account_storage(&target, &U256::ZERO, &U256::ONE);
    for (price, tip, basefee, effective) in
        [(5, None, 3, 5), (20, Some(2), 3, 5), (20, Some(2), 11, 13)]
    {
        let block_env = BlockEnvExt {
            basefee: U256::from(basefee),
            ..Default::default()
        };
        let mut evm = fixture.api.inner.new_evm(block_env, db.clone());
        let original_caller = evm.read_account_info(&caller).unwrap();
        let original_target = evm.read_account_info(&target).unwrap();
        for gas in [50_000, 100_000, 50_000] {
            let mut request = call_request(caller, target);
            request.nonce = Some(4);
            request.value = Some(U256::from(7));
            request.gas = Some(gas);
            match tip {
                None => request.gas_price = Some(price),
                Some(tip) => {
                    request.max_fee_per_gas = Some(price);
                    request.max_priority_fee_per_gas = Some(tip);
                }
            }
            let tx = fixture
                .api
                .inner
                .create_txn_env(&BlockInfo::default(), request, &mut evm)
                .unwrap();
            let normal = fixture.api.inner.transact(&mut evm, tx.clone()).unwrap();
            let estimated = fixture
                .api
                .inner
                .transact_for_estimation(&mut evm, tx.clone())
                .unwrap();
            assert!(estimated.is_success(), "{estimated:#?}");
            assert!(estimated.tx_gas_used() < estimated.total_gas_spent);
            assert_eq!(normal.tx_gas_used(), estimated.tx_gas_used());
            assert_eq!(
                output_words(&success_output(estimated)),
                vec![
                    U256::from(effective),
                    U256::from(basefee),
                    balance - U256::from(7),
                    U256::from(7),
                    U256::ONE,
                    U256::ZERO,
                ]
            );
            assert_eq!(
                output_words(&success_output(normal.clone()))[2],
                balance - U256::from(7)
            );
            // Repeated calls start from the original state.
            assert_eq!(fixture.api.inner.transact(&mut evm, tx).unwrap(), normal);
            let disabled_features = fixture.api.inner.evm_cfg.cfg.disabled_features;
            assert!(!disabled_features.contains(EvmFeatures::FEE_CHARGE));
            assert_eq!(evm.read_account_info(&caller).unwrap(), original_caller);
            assert_eq!(evm.read_account_info(&target).unwrap(), original_target);
        }
    }
    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_estimate_uses_shared_transfer_and_validation_policy() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;

    let transfer = call_request(addresses.funded, addresses.empty);
    assert_eq!(
        estimate(&fixture.api, transfer, None).await.unwrap(),
        U256::from(MIN_TRANSACTION_GAS)
    );

    let transfer_with_low_request_gas = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(addresses.empty)
            .gas_limit(20_000),
        other: Default::default(),
    };
    assert_eq!(
        estimate(&fixture.api, transfer_with_low_request_gas, None)
            .await
            .unwrap(),
        U256::from(MIN_TRANSACTION_GAS)
    );

    let value_without_balance = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.empty)
            .to(addresses.funded)
            .value(U256::ONE),
        other: Default::default(),
    };
    // Like the Writer, neither calls nor estimation synthesize a balance to pay tx.value.
    assert_eq!(
        execute_arc_estimate_probe(
            &fixture.api,
            value_without_balance.clone(),
            None,
            MIN_TRANSACTION_GAS,
        )
        .stop,
        InstrStop::OutOfFunds
    );
    let insufficient = estimate(&fixture.api, value_without_balance, None)
        .await
        .unwrap_err();
    assert_eq!(
        insufficient.code(),
        DebankErrorCode::BalanceExhausted as i32
    );
    assert_eq!(insufficient.message(), "Halted: OutOfFunds");

    let fee_without_balance = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.empty)
            .to(addresses.funded)
            .gas_price(1),
        other: Default::default(),
    };
    assert_eq!(
        estimate(&fixture.api, fee_without_balance, None)
            .await
            .unwrap(),
        U256::from(MIN_TRANSACTION_GAS)
    );

    let contract_sender = call_request(addresses.environment, addresses.empty);
    assert_eq!(
        estimate(&fixture.api, contract_sender, None).await.unwrap(),
        U256::from(MIN_TRANSACTION_GAS)
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_estimate_handles_gas_dependent_revert_and_returns_executable_gas() {
    let fixture = build_arc_fixture(100);
    let request = call_request(fixture.addresses.funded, fixture.addresses.gas_guard);

    let estimated: u64 = estimate(&fixture.api, request.clone(), None)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert!(estimated < ARC_RPC_GAS_CAP);
    assert!(
        execute_arc_estimate_probe(&fixture.api, request.clone(), None, estimated).is_success()
    );
    assert_eq!(
        execute_arc_estimate_probe(
            &fixture.api,
            request,
            None,
            estimated.saturating_sub(20_000),
        )
        .stop,
        InstrStop::Revert
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_estimate_uses_generic_block_overrides() {
    let fixture = build_arc_fixture(100);
    let request = call_request(fixture.addresses.funded, fixture.addresses.environment);

    let h_gas: u64 = estimate(&fixture.api, request.clone(), None)
        .await
        .unwrap()
        .try_into()
        .unwrap();
    let h_output = success_output(execute_arc_estimate_probe(
        &fixture.api,
        request.clone(),
        None,
        h_gas,
    ));
    let h_words = output_words(&h_output);
    assert_eq!(h_words[0], U256::from(ANCHOR_NUMBER));
    assert_eq!(h_words[1], U256::from(ANCHOR_BASE_FEE));
    assert_eq!(
        h_words[2],
        U256::from_be_slice(H256::repeat_byte(0xaa).as_slice())
    );

    let overridden_hash = H256::repeat_byte(0xcc);
    let mut block_hashes = BTreeMap::new();
    block_hashes.insert(ANCHOR_NUMBER, overridden_hash);
    let overridden = BlockOverrides {
        number: Some(U256::from(ANCHOR_NUMBER + 1)),
        base_fee: Some(U256::from(11)),
        block_hash: Some(block_hashes),
        ..Default::default()
    };
    let overridden_gas: u64 = estimate(&fixture.api, request.clone(), Some(overridden.clone()))
        .await
        .unwrap()
        .try_into()
        .unwrap();
    let overridden_output = success_output(execute_arc_estimate_probe(
        &fixture.api,
        request,
        Some(overridden),
        overridden_gas,
    ));
    let overridden_words = output_words(&overridden_output);
    assert_eq!(overridden_words[0], U256::from(ANCHOR_NUMBER + 1));
    assert_eq!(overridden_words[1], U256::from(11));
    assert_eq!(
        overridden_words[3],
        U256::from_be_slice(overridden_hash.as_slice())
    );

    fixture.close();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn arc_estimate_preserves_revert_and_normal_transaction_errors() {
    let fixture = build_arc_fixture(100);
    let addresses = fixture.addresses;

    let revert = estimate(
        &fixture.api,
        call_request(addresses.funded, addresses.revert),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(revert.code(), DebankErrorCode::EvmRevert as i32);
    assert_eq!(revert.message(), "");

    let blocked = estimate(
        &fixture.api,
        call_request(addresses.blocked, addresses.empty),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(blocked.code(), DebankErrorCode::EvmFailed as i32);
    assert!(blocked.message().contains("Blocked address"));

    let invalid_fee = CallRequest {
        inner: TransactionRequest::default()
            .from(addresses.funded)
            .to(addresses.empty)
            .gas_price(1)
            .max_fee_per_gas(2),
        other: Default::default(),
    };
    let invalid_fee = estimate(&fixture.api, invalid_fee, None).await.unwrap_err();
    assert_eq!(invalid_fee.code(), DebankErrorCode::InvalidParams as i32);
    assert_eq!(invalid_fee.message(), "Invalid fee parameters");

    let mut empty_authorization = TransactionRequest::default()
        .from(addresses.funded)
        .to(addresses.empty);
    empty_authorization.authorization_list = Some(Vec::new());
    let empty_authorization = estimate(
        &fixture.api,
        CallRequest {
            inner: empty_authorization,
            other: Default::default(),
        },
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        empty_authorization.code(),
        DebankErrorCode::EvmFailed as i32
    );
    assert!(empty_authorization
        .message()
        .to_ascii_lowercase()
        .contains("authorization"));

    fixture.close();
}

/// A multicall's calls run on one EVM give the same results as a fresh EVM per call.
#[test]
fn call_executor_matches_per_call_transact() {
    let api = ApiImpl::<(), SpecId, ArcChainConfig>::new(
        (),
        ChainCfg {
            spec: SpecId::OSAKA,
            chain_id: ARC_MAINNET_CHAIN_ID,
            tx_gas_limit_cap: None,
            enabled_features: EvmFeatures::empty(),
            disabled_features: EvmFeatures::empty(),
            max_code_size: None,
            max_initcode_size: None,
            max_blobs_per_tx: None,
        },
        Some(ArcChainConfig::mainnet()),
        None,
        None,
        None,
        false,
        false,
        String::new(),
        100,
        None,
        None,
        None,
    );
    let block_env = BlockEnvExt {
        number: U256::ONE,
        timestamp: U256::from(ARC_ZERO9_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET),
        basefee: U256::ONE,
        gas_limit: U256::from(BLOCK_GAS_LIMIT),
        ..Default::default()
    };
    assert_matches_transact(&api, &block_env, |tx| tx);
}
