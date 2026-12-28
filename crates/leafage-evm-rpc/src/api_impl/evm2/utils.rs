use crate::error::{database_rpc_err, invalid_params_rpc_err};
use evm2::bytecode::Bytecode;
use evm2::env::BlockEnvExt;
use evm2::evm::{CacheDB, DynDatabase};
use evm2::AccountInfo;
use evm2_inspectors::tracing::types::{CallTraceNode, TraceMemberOrder};
use evm2_inspectors::tracing::CallTraceArena;
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{Evm2State, EvmStorageWrapper, StateDB};
use leafage_evm_types::{
    AccountOverride, Address, BlockOverrides, DebankEvent, DebankID, DebankTrace, Header,
    StateOverride, H256, U256,
};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;

/// The pseudo token address debank clients use to query the chain's
/// native token through ERC20-shaped calls. Parsed once instead of per
/// request on the multicall hot path.
pub(crate) static NATIVE_TOKEN_SENTINEL: LazyLock<Address> =
    LazyLock::new(|| Address::from_str("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee").unwrap());

/// Whether eager batched prefetch is recommended for the storage behind
/// `db`, as `EvmStorageWrapper::supports_batched_reads` decides on the
/// revm path.
pub(crate) fn supports_batched_reads<S: StateDB<Evm2State>>(
    db: &CacheDB<evm2::evm::DbRef<EvmStorageWrapper<S>>>,
) -> bool {
    let storage = db.db.inner();
    storage.ovm_address.is_none() && !storage.zksync && storage.db.supports_batched_reads()
}

pub(crate) fn sample_evm2_cache_db<DB>(
    db: &CacheDB<DB>,
    max_contracts: usize,
    max_slots: usize,
) -> (Vec<Address>, Vec<(Address, U256, bool)>) {
    let mut contracts = Vec::new();
    for (&addr, maybe_info) in &db.cache.accounts {
        if addr.is_zero() || addr == *NATIVE_TOKEN_SENTINEL {
            continue;
        }
        if let Some(info) = maybe_info {
            if !info.is_empty_code_hash() && contracts.len() < max_contracts {
                contracts.push(addr);
            }
        }
    }

    let mut nonzero_slots = Vec::new();
    let mut zero_slots = Vec::new();
    for (&addr, storage) in &db.cache.storage {
        if addr.is_zero() || addr == *NATIVE_TOKEN_SENTINEL {
            continue;
        }
        let mut taken_owner = 0usize;
        for (&slot_u256, &val_u256) in &storage.slots {
            if taken_owner >= 16 {
                break;
            }
            if !val_u256.is_zero() {
                if nonzero_slots.len() < max_slots {
                    nonzero_slots.push((addr, slot_u256, true));
                    taken_owner += 1;
                }
            } else if nonzero_slots.len() + zero_slots.len() < max_slots * 2 {
                zero_slots.push((addr, slot_u256, false));
                taken_owner += 1;
            }
        }
        if nonzero_slots.len() >= max_slots {
            break;
        }
    }
    if nonzero_slots.len() < max_slots && !zero_slots.is_empty() {
        let rem = (max_slots - nonzero_slots.len()).min(zero_slots.len());
        nonzero_slots.extend_from_slice(&zero_slots[..rem]);
    }
    (contracts, nonzero_slots)
}

pub(crate) use crate::api_impl::utils::merge_execution_samples;

/// Applies the given block overrides to the [`CacheDB`] and [`BlockEnvExt`].
///
/// When `overrides.number` is greater than the current `env.number`, ensures that
/// `block_hash[number - 1]` is set (defaults to `current_block_hash` if not provided),
/// and returns `Some(hash)` as the parent block hash for EIP-2935 system call.
pub fn apply_block_overrides<DB>(
    mut overrides: BlockOverrides,
    db: &mut CacheDB<DB>,
    env: &mut BlockEnvExt,
    mut latest_header: Header,
) -> Option<Header>
where
    DB: DynDatabase,
{
    let mut header = None;

    if let Some(number) = overrides.number {
        if number > env.number {
            let number_u64: u64 = number.saturating_to();
            let block_hashes = overrides.block_hash.get_or_insert_with(Default::default);
            block_hashes
                .entry(number_u64 - 1)
                .or_insert(latest_header.parent_hash);
            block_hashes.entry(number_u64).or_insert(latest_header.hash);
            latest_header.number = number_u64;
            header = Some(latest_header);
        }
    }

    let BlockOverrides {
        number,
        difficulty,
        time,
        gas_limit,
        coinbase,
        random,
        base_fee,
        block_hash,
        blob_base_fee: _,
        beacon_root: _,
        withdrawals: _,
    } = overrides;

    if let Some(block_hashes) = block_hash {
        // override block hashes
        for (num, hash) in block_hashes {
            db.insert_block_hash(&U256::from(num), &hash);
        }
    }

    if let Some(number) = number {
        env.number = number.saturating_to();
    }
    if let Some(difficulty) = difficulty {
        env.difficulty = difficulty;
    }
    if let Some(time) = time {
        env.timestamp = U256::from(time);
    }
    if let Some(gas_limit) = gas_limit {
        env.gas_limit = U256::from(gas_limit);
    }
    if let Some(coinbase) = coinbase {
        env.beneficiary = coinbase;
    }
    if let Some(random) = random {
        env.prevrandao = random.into();
    }
    if let Some(base_fee) = base_fee {
        env.basefee = U256::from(base_fee.saturating_to::<u64>());
    }

    header
}

/// Applies the given state overrides (a set of [`AccountOverride`]) to the [`CacheDB`].
pub fn apply_state_overrides<DB>(overrides: StateOverride, db: &mut CacheDB<DB>) -> RpcResult<()>
where
    DB: DynDatabase,
{
    for (account, account_overrides) in overrides {
        apply_account_override(account, account_overrides, db)?;
    }
    Ok(())
}

/// Applies a single [`AccountOverride`] to the [`CacheDB`].
fn apply_account_override<DB>(
    account: Address,
    account_override: AccountOverride,
    db: &mut CacheDB<DB>,
) -> RpcResult<()>
where
    DB: DynDatabase,
{
    let mut info = db
        .get_account(&account)
        .map_err(|e| database_rpc_err(format!("Failed to get basic account info: {e}")))?
        .unwrap_or_else(AccountInfo::empty);
    // Taken before a `code` override replaces the hash; the `stateDiff` arm below needs it.
    let had_empty_code = info.is_empty_code_hash();

    if let Some(nonce) = account_override.nonce {
        info.nonce = nonce;
    }
    if let Some(code) = account_override.code {
        let code = Bytecode::new_raw_checked(code)
            .map_err(|err| invalid_params_rpc_err(format!("Invalid bytecode {}", err)))?;
        info.code_hash = code.hash_slow();
        info.code = Some(code);
    }
    if let Some(balance) = account_override.balance {
        info.balance = balance;
    }

    let storage_diff = match (account_override.state, account_override.state_diff) {
        (Some(_), Some(_)) => {
            return Err(invalid_params_rpc_err(format!(
                "account {:?} has both 'state' and 'stateDiff'",
                account
            )))
        }
        (None, None) => None,
        // `state` replaces the entire storage: unlisted slots read as zero.
        (Some(state), None) => {
            db.cache.storage.entry(account).or_default().wipe();
            Some(state)
        }
        // A `stateDiff` override that leaves the account empty treats it as newly created:
        // slots it does not list read as zero instead of falling through to the store. This
        // matches the revm path, where `mark_created` keeps the overridden account from being
        // cleared by EIP-161 on commit and as a side effect makes its unlisted slots read as
        // zero. Writing the cache directly needs no EIP-161 guard, but the zero reads are
        // still needed: non-archive stores (`StateDB::clear_storage` is a no-op there) keep
        // the storage rows of an account that self-destructed before Cancun, and once the
        // override makes the account exist, the cache would serve those stale rows. The
        // condition mirrors revm, which checks the code hash from before a `code` override
        // because it does not update the hash.
        (None, Some(state)) => {
            if info.balance.is_zero() && info.nonce == 0 && had_empty_code && !state.is_empty() {
                db.cache.storage.entry(account).or_default().wipe();
            }
            Some(state)
        }
    };

    if let Some(state) = storage_diff {
        for (slot, value) in state {
            db.insert_account_storage(&account, &slot.into(), &value.into());
        }
    }

    db.insert_account_info(&account, info);

    Ok(())
}

enum DebankTraceOrLog {
    Trace(DebankTraceNode),
    Log(DebankEvent),
}

struct DebankTraceNode {
    trace: DebankTrace,
    children: Vec<DebankTraceOrLog>,
}

fn build_trace_node(
    tx_id: H256,
    parent_trace_id: String,
    pos_in_parent_trace: usize,
    node: &CallTraceNode,
    nodes: &Vec<CallTraceNode>,
) -> DebankTraceNode {
    let mut debank_node = DebankTraceNode {
        trace: node.into(),
        children: Vec::new(),
    };

    debank_node.trace.parent_trace_id = parent_trace_id;
    debank_node.trace.pos_in_parent_trace = pos_in_parent_trace;
    debank_node.trace.tx_id = tx_id;
    debank_node.trace.id = debank_node.trace.debank_id();

    let id = debank_node.trace.id.clone();

    for pos in node.ordering.iter() {
        match &pos {
            TraceMemberOrder::Call(i) => {
                let child_node = &nodes[node.children[*i]];
                // revm-inspectors leaves value-free precompile calls out of the
                // call tree; evm2-inspectors keeps them and only marks them.
                let precompile = child_node.trace.maybe_precompile == Some(true)
                    && child_node.trace.value.is_zero();
                if !child_node.trace.success || precompile {
                    continue;
                }
                let child_trace = build_trace_node(
                    tx_id,
                    id.clone(),
                    debank_node.children.len(),
                    child_node,
                    nodes,
                );
                if child_trace.trace.storage_change {
                    debank_node.trace.storage_change = true;
                }
                debank_node
                    .children
                    .push(DebankTraceOrLog::Trace(child_trace));
            }
            TraceMemberOrder::Log(i) => {
                let mut child_event: DebankEvent = (&node.logs[*i]).into();
                child_event.pos_in_parent_trace = debank_node.children.len();
                child_event.tx_id = tx_id;
                child_event.parent_trace_id = id.clone();
                child_event.id = child_event.debank_id();
                debank_node
                    .children
                    .push(DebankTraceOrLog::Log(child_event));
            }
            _ => {}
        }
    }
    debank_node
}

fn finish_build_traces(
    node: &mut DebankTraceNode,
    traces: &mut Vec<DebankTrace>,
    events: &mut Vec<DebankEvent>,
) {
    traces.push(node.trace.clone());
    for child in node.children.iter_mut() {
        match child {
            DebankTraceOrLog::Trace(trace) => {
                trace.trace.parent_trace_id = node.trace.id.clone();
                finish_build_traces(trace, traces, events);
            }
            DebankTraceOrLog::Log(log) => {
                events.push(log.clone());
            }
        }
    }
}

pub(crate) fn build_debank_traces(
    tx_id: H256,
    traces: CallTraceArena,
) -> (Vec<DebankTrace>, Vec<DebankEvent>) {
    let nodes = traces.into_nodes();
    if nodes.is_empty() {
        return (vec![], vec![]);
    }
    let mut top = build_trace_node(tx_id, "".to_string(), 0, &nodes[0], &nodes);
    let mut traces = vec![];
    let mut events = vec![];
    finish_build_traces(&mut top, &mut traces, &mut events);
    (traces, events)
}

/// Spawns a blocking task with automatic cancellation handling.
///
/// 1. Internally initializes a `CancellationToken` and a `DropGuard`.
/// 2. Triggers cancellation automatically if the returned Future is dropped.
/// 3. Provides the token to the closure to allow for internal cancellation checks.
pub async fn spawn_blocking_with_cancel<F, R>(task: F) -> Result<R, JoinError>
where
    F: FnOnce(CancellationToken) -> R + Send + 'static,
    R: Send + 'static,
{
    let token = CancellationToken::new();

    let _guard = token.clone().drop_guard();

    tokio::task::spawn_blocking(move || task(token)).await
}

/// [`spawn_blocking_with_cancel`] gated by an optional concurrency
/// limiter (`None` keeps the old unbounded behavior) — used for both
/// the EVM execution limiter and the state-read limiter. Waiting
/// happens on the async side (cheap and cancellable — a dropped caller
/// releases its queue slot); the permit is moved into the blocking task
/// so it is held until execution really finishes.
pub async fn spawn_blocking_limited_with_cancel<F, R>(
    limiter: Option<Arc<Semaphore>>,
    task: F,
) -> Result<R, JoinError>
where
    F: FnOnce(CancellationToken) -> R + Send + 'static,
    R: Send + 'static,
{
    let permit = match limiter {
        // acquire_owned only errors when the semaphore is closed, which never happens here.
        Some(sem) => sem.acquire_owned().await.ok(),
        None => None,
    };

    let token = CancellationToken::new();

    let _guard = token.clone().drop_guard();

    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task(token)
    })
    .await
}

/// [`spawn_blocking_limited_with_cancel`] holding `permits` permits for
/// the lifetime of the blocking task. Used by parallel multicall, where
/// one request fans out onto `permits` worker threads and each must be
/// accounted against the EVM exec limiter — the builder guarantees
/// `permits` never exceeds the semaphore's total, so acquire_many
/// cannot deadlock.
pub async fn spawn_blocking_limited_many_with_cancel<F, R>(
    limiter: Option<Arc<Semaphore>>,
    permits: u32,
    task: F,
) -> Result<R, JoinError>
where
    F: FnOnce(CancellationToken) -> R + Send + 'static,
    R: Send + 'static,
{
    let permit = match limiter {
        Some(sem) => sem.acquire_many_owned(permits).await.ok(),
        None => None,
    };

    let token = CancellationToken::new();

    let _guard = token.clone().drop_guard();

    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task(token)
    })
    .await
}
#[cfg(test)]
mod tests {
    use super::*;
    use evm2::evm::{DbRef, DynDatabase};
    use std::sync::atomic::AtomicU64;
    use std::sync::{atomic, Arc};
    use std::time::Duration;
    use tokio::time::timeout;

    #[derive(Debug, thiserror::Error)]
    #[error("mock error")]
    struct MockErr;

    /// DatabaseRef mock counting underlying reads.
    #[derive(Debug, Default)]
    struct Counting {
        reads: AtomicU64,
    }

    impl evm2::evm::DatabaseRef for &Counting {
        type Error = MockErr;
        fn get_account(&self, _address: &Address) -> Result<Option<AccountInfo>, MockErr> {
            self.reads.fetch_add(1, atomic::Ordering::SeqCst);
            Ok(Some(AccountInfo {
                nonce: 7,
                ..Default::default()
            }))
        }
        fn get_code_by_hash(&self, _code_hash: &H256) -> Result<Bytecode, MockErr> {
            self.reads.fetch_add(1, atomic::Ordering::SeqCst);
            Ok(Bytecode::default())
        }
        fn get_storage(&self, _address: &Address, _index: &U256) -> Result<U256, MockErr> {
            self.reads.fetch_add(1, atomic::Ordering::SeqCst);
            Ok(U256::from(42u64))
        }
        fn get_block_hash(&self, _number: &U256) -> Result<H256, MockErr> {
            self.reads.fetch_add(1, atomic::Ordering::SeqCst);
            Ok(H256::ZERO)
        }
    }

    /// evm2's `CacheDB`, which the requests read through, takes the place of
    /// `RequestCacheDB`: repeated reads within one request hit its cache.
    #[test]
    fn request_cache_db_caches_repeated_reads() {
        let counting = Counting::default();
        let mut db = CacheDB::new(DbRef::new(&counting));
        let addr = Address::with_last_byte(1);

        // Values pass through unchanged...
        assert_eq!(db.get_account(&addr).unwrap().unwrap().nonce, 7);
        assert_eq!(
            db.get_storage(&addr, &U256::from(5u64)).unwrap(),
            U256::from(42u64)
        );
        let after_first = counting.reads.load(atomic::Ordering::SeqCst);

        // ...and repeats are served from the request-local cache.
        for _ in 0..10 {
            assert_eq!(db.get_account(&addr).unwrap().unwrap().nonce, 7);
            assert_eq!(
                db.get_storage(&addr, &U256::from(5u64)).unwrap(),
                U256::from(42u64)
            );
        }
        assert_eq!(counting.reads.load(atomic::Ordering::SeqCst), after_first);
    }

    /// A store that lost an account but kept its storage rows, as a non-archive store does
    /// for an account that self-destructed before Cancun.
    #[derive(Debug)]
    struct StaleStorage;

    const STALE: U256 = U256::from_limbs([0x1234, 0, 0, 0]);

    impl evm2::evm::DatabaseRef for &StaleStorage {
        type Error = MockErr;
        fn get_account(&self, _address: &Address) -> Result<Option<AccountInfo>, MockErr> {
            Ok(None)
        }
        fn get_code_by_hash(&self, _code_hash: &H256) -> Result<Bytecode, MockErr> {
            Ok(Bytecode::default())
        }
        fn get_storage(&self, _address: &Address, _index: &U256) -> Result<U256, MockErr> {
            Ok(STALE)
        }
        fn get_block_hash(&self, _number: &U256) -> Result<H256, MockErr> {
            Ok(H256::ZERO)
        }
    }

    /// Slot 0 of an account overridden with `stateDiff: {1: 1}` plus `extra`.
    fn unlisted_slot_after_state_diff(extra: AccountOverride) -> U256 {
        let mut db = CacheDB::new(DbRef::new(&StaleStorage));
        let addr = Address::with_last_byte(0x45);
        let mut account_override = extra;
        account_override.state_diff = Some(
            [(H256::with_last_byte(1), H256::with_last_byte(1))]
                .into_iter()
                .collect(),
        );
        let overrides: StateOverride = [(addr, account_override)].into_iter().collect();
        apply_state_overrides(overrides, &mut db).unwrap();
        assert_eq!(
            db.get_storage(&addr, &U256::from(1u64)).unwrap(),
            U256::from(1u64)
        );
        db.get_storage(&addr, &U256::ZERO).unwrap()
    }

    /// Mirrors the revm path's `mark_created`: a `stateDiff` override that leaves the account
    /// empty reads unlisted slots as zero, while a non-empty one reads them from the store.
    #[test]
    fn state_diff_on_empty_account_ignores_stale_storage() {
        // Empty after the override, by revm's check: unlisted slots read zero.
        assert_eq!(
            unlisted_slot_after_state_diff(AccountOverride::default()),
            U256::ZERO
        );
        // revm checks the code hash from before the `code` override, so this still counts as
        // empty.
        let with_code =
            AccountOverride::default().with_code(alloy::primitives::Bytes::from_static(&[0x00]));
        assert_eq!(unlisted_slot_after_state_diff(with_code), U256::ZERO);
        // Not empty: revm keeps the store's slots, and so does this path.
        let with_balance = AccountOverride::default().with_balance(U256::from(1u64));
        assert_eq!(unlisted_slot_after_state_diff(with_balance), STALE);
    }

    #[tokio::test]
    async fn test_normal_execution() {
        let result = spawn_blocking_with_cancel(|_token| {
            std::thread::sleep(Duration::from_millis(10));
            42
        })
        .await
        .expect("Task failed");

        assert_eq!(result, 42);
    }

    #[tokio::test]
    async fn test_spawn_blocking_with_cancel() {
        // Dropping the caller's future (here: on timeout) must cancel the token the
        // blocking task polls. Assert on the observed cancellation rather than on how
        // many iterations fit into the timeout, which depends on scheduler timing.
        const MAX_ITERATIONS: u64 = 500;
        let iterations = Arc::new(AtomicU64::new(0));
        let iterations_clone = iterations.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let res = timeout(
            Duration::from_millis(50),
            spawn_blocking_with_cancel(move |token| {
                while !token.is_cancelled()
                    && iterations_clone.load(atomic::Ordering::SeqCst) < MAX_ITERATIONS
                {
                    iterations_clone.fetch_add(1, atomic::Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(10));
                }
                done_tx.send(token.is_cancelled()).unwrap();
            }),
        )
        .await;
        assert!(
            res.is_err(),
            "task must still be running when the timeout fires"
        );

        let cancelled =
            tokio::task::spawn_blocking(move || done_rx.recv_timeout(Duration::from_secs(5)))
                .await
                .unwrap()
                .expect("blocking task did not finish");
        assert!(cancelled, "blocking task must observe cancellation");
        assert!(iterations.load(atomic::Ordering::SeqCst) < MAX_ITERATIONS);
    }

    /// Events take the log's own address. On mainnet every log comes from `LOG*`, whose
    /// address is the frame's execution address under every call scheme, so events keep
    /// the address they had when it was taken from the frame.
    #[test]
    fn mainnet_event_emitter_is_the_frame_execution_address() {
        use crate::api_impl::evm2::core::test_executor::{block_env, legacy_tx, EthExecutor};
        use crate::api_impl::evm2::core::EvmExecutor;
        use alloy::primitives::{keccak256, B256};
        use evm2::evm::InMemoryDB;
        use evm2_inspectors::tracing::TracingInspectorConfig;

        // PUSH1 tag, PUSH0, PUSH0, LOG1, then `suffix`.
        fn log1(tag: u8, suffix: &[u8]) -> Vec<u8> {
            let mut code = vec![0x60, tag, 0x5f, 0x5f, 0xa1];
            code.extend_from_slice(suffix);
            code
        }
        // CALL / CALLCODE / DELEGATECALL `to` with no value, input or output.
        fn call(opcode: u8, to: Address) -> Vec<u8> {
            let stack_args = if opcode == 0xf4 { 4 } else { 5 };
            let mut code = vec![0x5f; stack_args];
            code.push(0x73);
            code.extend_from_slice(to.as_slice());
            code.extend_from_slice(&[0x5a, opcode, 0x50]);
            code
        }
        // CREATE, or CREATE2 with `salt`, of a 6-byte init code stored at memory[26..32].
        fn create(init_code: &[u8], salt: Option<u8>) -> Vec<u8> {
            let mut code = vec![0x65];
            code.extend_from_slice(init_code);
            code.extend_from_slice(&[0x5f, 0x52]);
            if let Some(salt) = salt {
                code.extend_from_slice(&[0x60, salt]);
            }
            code.extend_from_slice(&[0x60, 0x06, 0x60, 0x1a, 0x5f]);
            code.extend_from_slice(&[if salt.is_some() { 0xf5 } else { 0xf0 }, 0x50]);
            code
        }

        let caller = Address::repeat_byte(0x11);
        let root = Address::repeat_byte(0x10);
        let callee = Address::repeat_byte(0x20);
        let delegate = Address::repeat_byte(0x30);
        let callcode = Address::repeat_byte(0x40);
        let reverter = Address::repeat_byte(0x50);
        let create_init = log1(6, &[0x00]);
        let create2_init = log1(7, &[0x00]);
        let root_code = [
            log1(1, &[]),
            call(0xf1, callee),
            call(0xf4, delegate),
            call(0xf2, callcode),
            call(0xf1, reverter),
            create(&create_init, None),
            create(&create2_init, Some(1)),
            vec![0x00],
        ]
        .concat();

        let mut db = InMemoryDB::default();
        db.insert_account_info(
            &caller,
            AccountInfo {
                balance: U256::from(1_000_000_000u64),
                ..Default::default()
            },
        );
        for (address, code) in [
            (root, root_code),
            (callee, log1(2, &[0x00])),
            (delegate, log1(3, &[0x00])),
            (callcode, log1(4, &[0x00])),
            (reverter, log1(5, &[0x5f, 0x5f, 0xfd])),
        ] {
            let code = Bytecode::new_raw(code.into());
            db.insert_account_info(
                &address,
                AccountInfo {
                    nonce: 1,
                    code_hash: code.hash_slow(),
                    code: Some(code),
                    ..Default::default()
                },
            );
        }

        let api = EthExecutor::default();
        let inspect = |to: Address| {
            let tx = legacy_tx(caller, to, 0, 1_000_000, 0, U256::ZERO);
            api.inspect_tx_commit(
                &mut api.new_evm(block_env(), db.clone()),
                TracingInspectorConfig::default_parity().set_record_logs(true),
                |inspector| {
                    let arena = inspector.into_traces();
                    let nodes = arena.nodes().to_vec();
                    (nodes, build_debank_traces(H256::ZERO, arena).1)
                },
                tx,
            )
            .unwrap()
        };
        let assert_logs_match_frames = |nodes: &[CallTraceNode]| {
            for node in nodes {
                for log in &node.logs {
                    assert_eq!(log.address, node.execution_address(), "{node:#?}");
                }
            }
        };

        let (result, (nodes, events)) = inspect(root);
        assert!(result.is_success(), "{result:?}");
        assert_logs_match_frames(&nodes);
        let tag = |tag: u8| B256::with_last_byte(tag).to_string();
        assert_eq!(
            events
                .iter()
                .map(|event| (event.contract_id, event.selector.clone()))
                .collect::<Vec<_>>(),
            vec![
                (root, tag(1)),
                (callee, tag(2)),
                (root, tag(3)),
                (root, tag(4)),
                (root.create(1), tag(6)),
                (
                    root.create2(B256::with_last_byte(1), keccak256(&create2_init)),
                    tag(7)
                ),
            ]
        );

        // A reverted top-level frame keeps the same pairing, and its own log stays in the
        // events.
        let (result, (nodes, events)) = inspect(reverter);
        assert!(!result.is_success(), "{result:?}");
        assert_eq!(nodes[0].logs.len(), 1);
        assert_logs_match_frames(&nodes);
        assert_eq!(
            events
                .iter()
                .map(|event| (event.contract_id, event.selector.clone()))
                .collect::<Vec<_>>(),
            vec![(reverter, tag(5))]
        );
    }

    /// Block overrides set the evm2 block env as they set the revm one,
    /// including a number above u64.
    #[test]
    fn block_overrides_match_revm() {
        use alloy::primitives::{address, b256};
        let overrides = BlockOverrides {
            number: Some(U256::from(u64::MAX) + U256::from(5)),
            difficulty: Some(U256::from(7)),
            time: Some(1_700_000_000),
            gas_limit: Some(30_000_000),
            coinbase: Some(address!("0x00000000000000000000000000000000000000c0")),
            random: Some(b256!(
                "0x00000000000000000000000000000000000000000000000000000000000000ab"
            )),
            base_fee: Some(U256::from(9)),
            ..Default::default()
        };
        let header: Header = Header::default();

        let mut revm_db = revm::database::CacheDB::new(revm::database::EmptyDB::default());
        let mut revm_env = revm::context::BlockEnv::default();
        let revm_header = crate::api_impl::utils::apply_block_overrides(
            overrides.clone(),
            &mut revm_db,
            &mut revm_env,
            header.clone(),
        );
        let mut db = CacheDB::new(evm2::evm::EmptyDB::default());
        let mut env = BlockEnvExt::default();
        let evm2_header = apply_block_overrides(overrides, &mut db, &mut env, header);

        assert_eq!(evm2_header, revm_header);
        assert_eq!(env.number, revm_env.number);
        assert_eq!(env.difficulty, revm_env.difficulty);
        assert_eq!(env.timestamp, revm_env.timestamp);
        assert_eq!(env.gas_limit, U256::from(revm_env.gas_limit));
        assert_eq!(env.beneficiary, revm_env.beneficiary);
        assert_eq!(
            env.prevrandao,
            U256::from_be_bytes(revm_env.prevrandao.unwrap().0)
        );
        assert_eq!(env.basefee, U256::from(revm_env.basefee));
    }
}
