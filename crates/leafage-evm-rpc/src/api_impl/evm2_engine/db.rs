//! Leafage storage and request overrides for evm2.

use crate::api_impl::engine::prefetch_addresses;
use crate::error::{database_rpc_err, invalid_params_rpc_err};
use evm2::bytecode::Bytecode;
use evm2::evm::{CacheDB, DbResult, DynDatabase};
use evm2::{AccountInfo, DatabaseError};
use jsonrpsee::core::RpcResult;
use leafage_evm_storage::{EvmStorageWrapper, StateDB};
use leafage_evm_types::{Address, CallRequest, StateOverride, H256, KECCAK256_EMPTY, U256};
use std::fmt::Debug;
use tokio_util::sync::CancellationToken;

/// Converts an account as the storage returns it.
pub(crate) type ReadAccount = fn(revm::state::AccountInfo) -> AccountInfo;

/// The storage as an evm2 database. Reads go through [`EvmStorageWrapper`],
/// so its key normalization and chain-specific account reads still apply.
#[derive(Clone)]
pub(crate) struct Store<S> {
    db: EvmStorageWrapper<S>,
    read_account: ReadAccount,
}

impl<S> Store<S> {
    pub(crate) fn new(db: EvmStorageWrapper<S>, read_account: ReadAccount) -> Self {
        Self { db, read_account }
    }
}

/// The per-request state: the storage behind a cache that holds the
/// overrides and the prefetched accounts.
pub(crate) type Evm2Db<S> = CacheDB<Store<S>>;

/// The default [`ReadAccount`].
pub(crate) fn account_info(info: revm::state::AccountInfo) -> AccountInfo {
    let code = info.code.map(|code| {
        let code = Bytecode::from_stored(code.original_bytes());
        code.seed_hash(info.code_hash);
        code
    });
    AccountInfo::new(info.balance, info.nonce, info.code_hash, code)
}

fn db_error(err: impl std::error::Error + Send + Sync + 'static) -> DatabaseError {
    DatabaseError::new(err, true)
}

impl<S> DynDatabase for Store<S>
where
    S: StateDB + Debug + Send + Sync + 'static,
{
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        use revm::DatabaseRef as _;
        Ok(self
            .db
            .basic_ref(*address)
            .map_err(db_error)?
            .map(self.read_account))
    }

    fn get_code_by_hash(&mut self, code_hash: &H256) -> DbResult<Bytecode> {
        use revm::DatabaseRef as _;
        let code = self.db.code_by_hash_ref(*code_hash).map_err(db_error)?;
        let code = Bytecode::from_stored(code.original_bytes());
        code.seed_hash(*code_hash);
        Ok(code)
    }

    fn get_storage(&mut self, address: &Address, key: &U256) -> DbResult<U256> {
        use revm::DatabaseRef as _;
        self.db.storage_ref(*address, *key).map_err(db_error)
    }

    fn get_block_hash(&mut self, number: &U256) -> DbResult<H256> {
        use revm::DatabaseRef as _;
        // Numbers past u64 have no block.
        match u64::try_from(*number) {
            Ok(number) => self.db.block_hash_ref(number).map_err(db_error),
            Err(_) => Ok(H256::ZERO),
        }
    }
}

pub(crate) fn new_db<S>(store: Store<S>) -> Evm2Db<S> {
    CacheDB::new(store)
}

/// Applies the state overrides, with the same rules as
/// [`crate::api_impl::utils::apply_state_overrides`].
pub(crate) fn apply_state_overrides<S>(
    overrides: StateOverride,
    db: &mut Evm2Db<S>,
) -> RpcResult<()>
where
    S: StateDB + Debug + Send + Sync + 'static,
{
    for (address, account_override) in overrides {
        let mut info = DynDatabase::get_account(db, &address)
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
        let slots = match (account_override.state, account_override.state_diff) {
            (Some(_), Some(_)) => {
                return Err(invalid_params_rpc_err(format!(
                    "account {:?} has both 'state' and 'stateDiff'",
                    address
                )))
            }
            (None, None) => None,
            // `state` replaces all storage: unlisted slots read as zero.
            (Some(state), None) => {
                db.cache.storage.entry(address).or_default().wipe();
                Some(state)
            }
            (None, Some(state)) => Some(state),
        };
        for (slot, value) in slots.into_iter().flatten() {
            db.insert_account_storage(&address, &slot.into(), &value.into());
        }
        db.insert_account_info(&address, info);
    }
    Ok(())
}

/// Caches the accounts and code a multicall's calls start from, in one
/// batched read each, like the revm engine's prefetch. Errors are dropped:
/// the calls then read on demand and report the error themselves.
pub(crate) fn prefetch_accounts<S>(
    requests: &[CallRequest],
    db: &mut Evm2Db<S>,
    cancel_token: &CancellationToken,
) where
    S: StateDB + Debug + Send + Sync + 'static,
{
    if !db.db.db.supports_batched_reads() {
        return;
    }
    let addresses = prefetch_addresses(requests, |address| db.cache.accounts.contains_key(address));
    if addresses.is_empty() {
        return;
    }
    let store = &db.db;
    let Ok(infos) = store.db.basic_many_ref(&addresses) else {
        return;
    };
    if cancel_token.is_cancelled() {
        return;
    }
    let mut code_hashes: Vec<H256> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for info in infos.iter().flatten() {
        let code_hash = info.code_hash;
        if code_hash.is_zero() || code_hash == KECCAK256_EMPTY {
            continue;
        }
        if !db.cache.contracts.contains_key(&code_hash) && seen.insert(code_hash) {
            code_hashes.push(code_hash);
        }
    }
    let read_account = store.read_account;
    if !code_hashes.is_empty() {
        if let Ok(codes) = store.db.code_by_hash_many_ref(&code_hashes) {
            for (code_hash, code) in code_hashes.into_iter().zip(codes) {
                let code = Bytecode::from_stored(code.original_bytes());
                code.seed_hash(code_hash);
                db.cache.contracts.insert(code_hash, code);
            }
        }
    }
    for (address, info) in addresses.into_iter().zip(infos) {
        match info {
            Some(info) => db.insert_account_info(&address, read_account(info)),
            None => {
                db.cache.accounts.insert(address, None);
            }
        }
    }
}
