use super::types::rpc::debank::FromEvm2;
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
    AccountOverride, Address, BlockInfo, BlockOverrides, DebankEvent, DebankID, DebankTrace,
    Header, StateOverride, H256, U256,
};

pub(crate) use crate::api_impl::utils::NATIVE_TOKEN_SENTINEL;

/// Whether eager batched prefetch is recommended for the storage behind
/// `db`, as `EvmStorageWrapper::supports_batched_reads` decides on the
/// revm path.
pub(crate) fn supports_batched_reads<S: StateDB<Evm2State>>(
    db: &CacheDB<evm2::evm::DbRef<EvmStorageWrapper<S>>>,
) -> bool {
    let storage = db.db.inner();
    storage.ovm_address.is_none() && !storage.zksync && storage.db.supports_batched_reads()
}

/// The block env of a block, with the values
/// [`leafage_evm_types::block_env_from_block`] gives the revm path.
pub(crate) fn block_env_from_block(block: &BlockInfo) -> BlockEnvExt {
    let header = &block.header;
    let prevrandao: H256 = if header.difficulty.is_zero() {
        header.mix_hash
    } else {
        H256::ZERO
    };
    let blob_basefee = alloy::eips::eip7840::BlobParams::cancun()
        .calc_blob_fee(header.excess_blob_gas.unwrap_or(0));
    BlockEnvExt {
        number: U256::from(header.number),
        beneficiary: header.beneficiary,
        timestamp: U256::from(header.timestamp),
        gas_limit: U256::from(header.gas_limit),
        basefee: U256::from(header.base_fee_per_gas.unwrap_or_default()),
        difficulty: header.difficulty,
        prevrandao: prevrandao.into(),
        blob_basefee: U256::from(blob_basefee),
        ..Default::default()
    }
}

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

    // The revm block env keeps the number, gas limit and base fee as u64.
    if let Some(number) = number {
        env.number = U256::from(number.saturating_to::<u64>());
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
        (None, Some(state)) => Some(state),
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
        trace: FromEvm2::from(node),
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
                let mut child_event: DebankEvent = FromEvm2::from(&node.logs[*i]);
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

pub(crate) use crate::api_impl::utils::{
    spawn_blocking_limited_many_with_cancel, spawn_blocking_limited_with_cancel,
    spawn_blocking_with_cancel,
};
