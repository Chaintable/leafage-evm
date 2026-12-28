//! Monomorphized host abstraction shared across `revm` and `evm2` for ArbOS,
//! ApeChain, Classic precompiles, Stylus preparation, and retryable ticket state.
//!
//! Every method is statically dispatched (`<H: ArbHost>`) and `#[inline]`, so
//! neither engine pays dynamic dispatch or allocation overhead.

use crate::arbitrum::evm::ArbitrumExecutionContext;
use crate::arbitrum::evm2::ArbitrumEvmTypes;
use crate::arbitrum::precompile::ArbitrumContext;
use alloy::primitives::{keccak256, Address, Bytes, Log, B256, KECCAK256_EMPTY, U256};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ArbTransferError {
    OutOfFunds,
    OverflowPayment,
}

pub(crate) trait ArbHost {
    type Error: core::fmt::Debug;

    // --- Arbitrum execution context ---
    fn chain(&self) -> &ArbitrumExecutionContext;
    fn chain_mut(&mut self) -> &mut ArbitrumExecutionContext;

    // --- Config, block, and tx environment ---
    fn chain_id(&self) -> u64;
    fn max_code_size(&self) -> usize;
    fn block_number(&self) -> U256;
    fn block_timestamp(&self) -> U256;
    fn block_basefee(&self) -> u64;
    fn tx_origin(&self) -> Address;
    fn tx_aliases_caller(&self) -> bool;
    fn classic_block_number(&self) -> Option<u64>;

    // --- Journaled storage, blockhash, and logs ---
    fn sload(&mut self, account: Address, slot: U256) -> Result<U256, Self::Error>;
    fn sstore(&mut self, account: Address, slot: U256, value: U256) -> Result<(), Self::Error>;
    /// Reads committed storage (accepted tx overlay + backing DB), ignoring uncommitted
    /// in-flight `sstore`s and without loading or warming `account` / `slot`.
    fn committed_storage(&mut self, account: Address, slot: U256) -> Result<U256, Self::Error>;
    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error>;
    fn log(&mut self, log: Log);

    // --- Journaled account reads & mutations ---
    fn account_balance(&mut self, account: Address) -> Result<U256, Self::Error>;
    fn account_nonce(&mut self, account: Address) -> Result<u64, Self::Error>;
    fn touch_account(&mut self, account: Address) -> Result<(), Self::Error>;
    fn transfer_balance(
        &mut self,
        from: Address,
        to: Address,
        value: U256,
    ) -> Result<Option<ArbTransferError>, Self::Error>;
    fn incr_balance(&mut self, account: Address, amount: U256) -> Result<bool, Self::Error>;
    fn decr_balance(&mut self, account: Address, amount: U256) -> Result<bool, Self::Error>;
    fn account_code(&mut self, account: Address) -> Result<(Bytes, bool), Self::Error>;
    fn overwrite_account_code(
        &mut self,
        account: Address,
        new_code: Bytes,
    ) -> Result<Bytes, Self::Error>;

    // --- Warmth-preserving / untracked reads & tx-overlay inspection ---
    fn account_is_warm(&mut self, account: Address) -> bool;
    fn account_is_selfdestructed(&mut self, account: Address) -> bool;
    /// Returns `(address, is_selfdestructed)` for every account currently in the tx overlay.
    fn loaded_accounts(&mut self) -> Vec<(Address, bool)>;
    fn account_balance_without_warming(&mut self, account: Address) -> Result<U256, Self::Error>;
    fn account_nonce_and_code_hash_without_warming(
        &mut self,
        account: Address,
    ) -> Result<(u64, B256), Self::Error>;
    fn account_code_hash_without_warming(&mut self, account: Address) -> Result<B256, Self::Error>;
    /// Returns `Ok(None)` when `account` is self-destructed in the current transaction.
    fn account_code_and_hash_without_warming(
        &mut self,
        account: Address,
    ) -> Result<Option<(Bytes, B256)>, Self::Error>;
    fn account_code_without_warming(&mut self, account: Address) -> Result<Bytes, Self::Error>;
    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytes, String>;
}

// [evm2-migration] Transitional while revm and evm2 coexist; remove once the migration is complete.
impl<DB: revm::Database + revm::DatabaseRef> ArbHost for ArbitrumContext<DB> {
    type Error = <DB as revm::Database>::Error;

    #[inline]
    fn chain(&self) -> &ArbitrumExecutionContext {
        revm::context::ContextTr::chain(self)
    }

    #[inline]
    fn chain_mut(&mut self) -> &mut ArbitrumExecutionContext {
        revm::context::ContextTr::chain_mut(self)
    }

    #[inline]
    fn chain_id(&self) -> u64 {
        self.cfg.chain_id
    }

    #[inline]
    fn max_code_size(&self) -> usize {
        revm::context_interface::Cfg::max_code_size(&self.cfg)
    }

    #[inline]
    fn block_number(&self) -> U256 {
        self.block.number
    }

    #[inline]
    fn block_timestamp(&self) -> U256 {
        self.block.timestamp
    }

    #[inline]
    fn block_basefee(&self) -> u64 {
        self.block.basefee
    }

    #[inline]
    fn tx_origin(&self) -> Address {
        revm::context::Transaction::caller(&self.tx)
    }

    #[inline]
    fn tx_aliases_caller(&self) -> bool {
        self.tx.aliases_caller()
    }

    #[inline]
    fn classic_block_number(&self) -> Option<u64> {
        self.tx.context.classic_block_number
    }

    #[inline]
    fn sload(&mut self, account: Address, slot: U256) -> Result<U256, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut().load_account(account)?;
        self.journal_mut().sload(account, slot).map(|s| s.data)
    }

    #[inline]
    fn sstore(&mut self, account: Address, slot: U256, value: U256) -> Result<(), Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut().load_account(account)?;
        self.journal_mut().sstore(account, slot, value).map(|_| ())
    }

    #[inline]
    fn committed_storage(&mut self, account: Address, slot: U256) -> Result<U256, Self::Error> {
        revm::context::ContextTr::db_mut(self).storage(account, slot)
    }

    #[inline]
    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        revm::context::ContextTr::db_mut(self).block_hash(number)
    }

    #[inline]
    fn log(&mut self, log: Log) {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut().log(log);
    }

    #[inline]
    fn account_balance(&mut self, account: Address) -> Result<U256, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut()
            .load_account(account)
            .map(|acc| acc.data.info.balance)
    }

    #[inline]
    fn account_nonce(&mut self, account: Address) -> Result<u64, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut()
            .load_account(account)
            .map(|acc| acc.data.info.nonce)
    }

    #[inline]
    fn touch_account(&mut self, account: Address) -> Result<(), Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut().touch_account(account);
        Ok(())
    }

    #[inline]
    fn transfer_balance(
        &mut self,
        from: Address,
        to: Address,
        value: U256,
    ) -> Result<Option<ArbTransferError>, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        use revm::context_interface::journaled_state::TransferError;
        if value.is_zero() || from == to {
            return Ok(None);
        }
        Ok(self
            .journal_mut()
            .transfer(from, to, value)?
            .map(|err| match err {
                TransferError::OutOfFunds => ArbTransferError::OutOfFunds,
                TransferError::OverflowPayment => ArbTransferError::OverflowPayment,
                _ => ArbTransferError::OutOfFunds,
            }))
    }

    #[inline]
    fn incr_balance(&mut self, account: Address, amount: U256) -> Result<bool, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        use revm::context_interface::journaled_state::account::JournaledAccountTr;
        let mut acc = self.journal_mut().load_account_mut(account)?;
        Ok(acc.data.incr_balance(amount))
    }

    #[inline]
    fn decr_balance(&mut self, account: Address, amount: U256) -> Result<bool, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        use revm::context_interface::journaled_state::account::JournaledAccountTr;
        let mut acc = self.journal_mut().load_account_mut(account)?;
        Ok(acc.data.decr_balance(amount))
    }

    #[inline]
    fn account_code(&mut self, account: Address) -> Result<(Bytes, bool), Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        self.journal_mut()
            .code(account)
            .map(|load| (load.data, load.is_cold))
    }

    #[inline]
    fn overwrite_account_code(
        &mut self,
        account: Address,
        new_code: Bytes,
    ) -> Result<Bytes, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        let old_code = self
            .journal_mut()
            .load_account_with_code(account)?
            .data
            .info
            .code
            .as_ref()
            .map(|code| code.original_bytes())
            .unwrap_or_default();
        self.journal_mut()
            .set_code(account, revm::state::Bytecode::new_legacy(new_code));
        Ok(old_code)
    }

    #[inline]
    fn account_is_warm(&mut self, account: Address) -> bool {
        use revm::context::ContextTr;
        let journal = self.journal();
        journal.warm_addresses.is_warm(&account)
            || journal
                .state
                .get(&account)
                .is_some_and(|acc| !acc.is_cold_transaction_id(journal.transaction_id))
    }

    #[inline]
    fn account_is_selfdestructed(&mut self, account: Address) -> bool {
        use revm::context::ContextTr;
        self.journal()
            .state
            .get(&account)
            .is_some_and(|acc| acc.is_selfdestructed())
    }

    #[inline]
    fn loaded_accounts(&mut self) -> Vec<(Address, bool)> {
        use revm::context::ContextTr;
        self.journal()
            .state
            .iter()
            .map(|(&addr, acc)| (addr, acc.is_selfdestructed()))
            .collect()
    }

    #[inline]
    fn account_balance_without_warming(&mut self, account: Address) -> Result<U256, Self::Error> {
        use revm::context::ContextTr;
        match self.journal().state.get(&account) {
            Some(acc) if acc.is_selfdestructed() => Ok(U256::ZERO),
            Some(acc) => Ok(acc.info.balance),
            None => self
                .db_mut()
                .basic(account)
                .map(|info| info.map(|i| i.balance).unwrap_or_default()),
        }
    }

    #[inline]
    fn account_nonce_and_code_hash_without_warming(
        &mut self,
        account: Address,
    ) -> Result<(u64, B256), Self::Error> {
        use revm::context::ContextTr;
        match self.journal().state.get(&account) {
            Some(acc) if acc.is_selfdestructed() => Ok((0, KECCAK256_EMPTY)),
            Some(acc) => Ok((acc.info.nonce, acc.info.code_hash)),
            None => self.db_mut().basic(account).map(|info| {
                info.map(|i| (i.nonce, i.code_hash))
                    .unwrap_or((0, KECCAK256_EMPTY))
            }),
        }
    }

    #[inline]
    fn account_code_hash_without_warming(&mut self, account: Address) -> Result<B256, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        let checkpoint = self.journal_mut().checkpoint();
        let result = self.journal_mut().load_account(account).map(|acc| {
            if acc.data.is_selfdestructed() {
                KECCAK256_EMPTY
            } else {
                acc.data
                    .info
                    .code
                    .as_ref()
                    .map(|code| code.hash_slow())
                    .unwrap_or(acc.data.info.code_hash)
            }
        });
        self.journal_mut().checkpoint_revert(checkpoint);
        result
    }

    #[inline]
    fn account_code_and_hash_without_warming(
        &mut self,
        account: Address,
    ) -> Result<Option<(Bytes, B256)>, Self::Error> {
        use revm::context::{ContextTr, JournalTr};
        let checkpoint = self.journal_mut().checkpoint();
        let result = self
            .journal_mut()
            .load_account_with_code(account)
            .map(|loaded| {
                if loaded.data.is_selfdestructed() {
                    None
                } else {
                    let (code, code_hash) = loaded
                        .data
                        .info
                        .code
                        .as_ref()
                        .map(|code| (code.original_bytes(), code.hash_slow()))
                        .unwrap_or((Bytes::new(), loaded.data.info.code_hash));
                    Some((code, code_hash))
                }
            });
        self.journal_mut().checkpoint_revert(checkpoint);
        result
    }

    #[inline]
    fn account_code_without_warming(&mut self, account: Address) -> Result<Bytes, Self::Error> {
        use revm::context::ContextTr;
        enum Source {
            Ready(Bytes),
            Hash(B256),
            Unloaded,
        }
        let source = match self.journal().state.get(&account) {
            Some(acc) if acc.is_selfdestructed() => Source::Ready(Bytes::new()),
            Some(acc) => match &acc.info.code {
                Some(code) => Source::Ready(code.original_bytes()),
                None => Source::Hash(acc.info.code_hash),
            },
            None => Source::Unloaded,
        };
        let load_by_hash =
            |this: &mut Self, hash: B256| -> Result<Bytes, <DB as revm::Database>::Error> {
                if hash == B256::ZERO || hash == KECCAK256_EMPTY {
                    return Ok(Bytes::new());
                }
                this.db_mut().code_by_hash(hash).map(|c| c.original_bytes())
            };
        match source {
            Source::Ready(code) => Ok(code),
            Source::Hash(hash) => load_by_hash(self, hash),
            Source::Unloaded => {
                let Some(info) = self.db_mut().basic(account)? else {
                    return Ok(Bytes::new());
                };
                match info.code {
                    Some(code) => Ok(code.original_bytes()),
                    None => load_by_hash(self, info.code_hash),
                }
            }
        }
    }

    #[inline]
    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytes, String> {
        use revm::context::ContextTr;
        for acc in self.journal().state.values() {
            if acc.is_selfdestructed() || acc.info.code_hash != code_hash {
                continue;
            }
            if let Some(code) = &acc.info.code {
                let bytes = code.original_bytes();
                if !bytes.is_empty() {
                    return Ok(bytes);
                }
            }
        }
        if code_hash == B256::ZERO || code_hash == KECCAK256_EMPTY {
            return Ok(Bytes::new());
        }
        // Use `code_by_hash_ref` (`&DB`) so a miss does not cache an empty entry in `CacheDB.contracts`.
        self.db()
            .code_by_hash_ref(code_hash)
            .map(|code| code.original_bytes())
            .map_err(|e| format!("{e:?}"))
    }
}

impl<'db> ArbHost for evm2::Evm<'db, ArbitrumEvmTypes> {
    type Error = evm2::DatabaseError;

    #[inline]
    fn chain(&self) -> &ArbitrumExecutionContext {
        &self.ext().exec
    }

    #[inline]
    fn chain_mut(&mut self) -> &mut ArbitrumExecutionContext {
        &mut self.ext_mut().exec
    }

    #[inline]
    fn chain_id(&self) -> u64 {
        self.version().chain_id
    }

    #[inline]
    fn max_code_size(&self) -> usize {
        self.version().max_code_size
    }

    #[inline]
    fn block_number(&self) -> U256 {
        self.block().number
    }

    #[inline]
    fn block_timestamp(&self) -> U256 {
        self.block().timestamp
    }

    #[inline]
    fn block_basefee(&self) -> u64 {
        self.block().basefee.saturating_to::<u64>()
    }

    #[inline]
    fn tx_origin(&self) -> Address {
        self.tx_env().origin
    }

    #[inline]
    fn tx_aliases_caller(&self) -> bool {
        self.tx_env().ext.aliases_caller
    }

    #[inline]
    fn classic_block_number(&self) -> Option<u64> {
        self.tx_env().ext.classic_block_number
    }

    #[inline]
    fn sload(&mut self, account: Address, slot: U256) -> Result<U256, Self::Error> {
        let eip2929 = self.feature(evm2::EvmFeatures::EIP2929);
        let mut acc = self.state_mut().account(&account)?;
        if eip2929 {
            acc.warm();
        }
        let storage = acc.storage();
        let handle = if eip2929 {
            storage
                .into_slot_with_skip_and_warm(slot, false)
                .map(|(h, _)| h)
        } else {
            storage.into_slot_with_skip(slot, false)
        }
        .map_err(|err| match err {
            evm2::LoadError::Database(e) => e,
            evm2::LoadError::ColdLoadSkipped => unreachable!("skip_cold_load is false"),
        })?;
        Ok(handle.current())
    }

    #[inline]
    fn sstore(&mut self, account: Address, slot: U256, value: U256) -> Result<(), Self::Error> {
        let eip2929 = self.feature(evm2::EvmFeatures::EIP2929);
        let mut acc = self.state_mut().account(&account)?;
        if eip2929 {
            acc.warm();
        }
        let storage = acc.storage();
        let mut handle = if eip2929 {
            storage
                .into_slot_with_skip_and_warm(slot, false)
                .map(|(h, _)| h)
        } else {
            storage.into_slot_with_skip(slot, false)
        }
        .map_err(|err| match err {
            evm2::LoadError::Database(e) => e,
            evm2::LoadError::ColdLoadSkipped => unreachable!("skip_cold_load is false"),
        })?;
        handle.write(value);
        Ok(())
    }

    #[inline]
    fn committed_storage(&mut self, account: Address, slot: U256) -> Result<U256, Self::Error> {
        self.state_mut().read_committed_storage(&account, &slot)
    }

    #[inline]
    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        use evm2::evm::DynDatabase as _;
        self.state_mut()
            .overlay_db_mut()
            .get_block_hash(&U256::from(number))
    }

    #[inline]
    fn log(&mut self, log: Log) {
        evm2::Evm::log(self, log);
    }

    #[inline]
    fn account_balance(&mut self, account: Address) -> Result<U256, Self::Error> {
        let mut acc = self.state_mut().account(&account)?;
        acc.warm();
        Ok(if acc.is_destructed() {
            U256::ZERO
        } else {
            acc.balance()
        })
    }

    #[inline]
    fn account_nonce(&mut self, account: Address) -> Result<u64, Self::Error> {
        let mut acc = self.state_mut().account(&account)?;
        acc.warm();
        Ok(if acc.is_destructed() { 0 } else { acc.nonce() })
    }

    #[inline]
    fn touch_account(&mut self, _account: Address) -> Result<(), Self::Error> {
        // `evm2::CacheDB::commit` flushes `changed_slots` regardless of `AccountFlags::TOUCHED`,
        // whereas setting `TOUCHED` on a `nonce == 0` fictional account (such as an unseeded
        // `ARBOS_STATE_ADDRESS` or `APE_YIELD_ADDRESS` in unit tests) would trigger EIP-161
        // `storage.wipe()` in `State::finalize_transaction`.
        Ok(())
    }

    #[inline]
    fn transfer_balance(
        &mut self,
        from: Address,
        to: Address,
        value: U256,
    ) -> Result<Option<ArbTransferError>, Self::Error> {
        if value.is_zero() || from == to {
            return Ok(None);
        }
        let from_balance = {
            let mut acc = self.state_mut().account(&from)?;
            acc.warm();
            acc.balance()
        };
        let Some(new_from) = from_balance.checked_sub(value) else {
            return Ok(Some(ArbTransferError::OutOfFunds));
        };
        let to_balance = {
            let mut acc = self.state_mut().account(&to)?;
            acc.warm();
            acc.balance()
        };
        let Some(new_to) = to_balance.checked_add(value) else {
            return Ok(Some(ArbTransferError::OverflowPayment));
        };
        self.state_mut().account(&from)?.set_balance(new_from);
        self.state_mut().account(&to)?.set_balance(new_to);
        Ok(None)
    }

    #[inline]
    fn incr_balance(&mut self, account: Address, amount: U256) -> Result<bool, Self::Error> {
        let mut acc = self.state_mut().account(&account)?;
        acc.warm();
        if amount.is_zero() {
            return Ok(true);
        }
        let Some(new_balance) = acc.balance().checked_add(amount) else {
            return Ok(false);
        };
        acc.set_balance(new_balance);
        Ok(true)
    }

    #[inline]
    fn decr_balance(&mut self, account: Address, amount: U256) -> Result<bool, Self::Error> {
        let mut acc = self.state_mut().account(&account)?;
        acc.warm();
        if amount.is_zero() {
            return Ok(true);
        }
        let Some(new_balance) = acc.balance().checked_sub(amount) else {
            return Ok(false);
        };
        acc.set_balance(new_balance);
        Ok(true)
    }

    #[inline]
    fn account_code(&mut self, account: Address) -> Result<(Bytes, bool), Self::Error> {
        let mut acc = self.state_mut().account(&account)?;
        let is_cold = acc.warm();
        let bytes = if acc.is_destructed() {
            Bytes::new()
        } else {
            acc.load_code()?.original_bytes()
        };
        Ok((bytes, is_cold))
    }

    #[inline]
    fn overwrite_account_code(
        &mut self,
        account: Address,
        new_code: Bytes,
    ) -> Result<Bytes, Self::Error> {
        let mut acc = self.state_mut().account(&account)?;
        acc.warm();
        let old_code = if acc.is_destructed() {
            Bytes::new()
        } else {
            acc.load_code()?.original_bytes()
        };
        acc.set_code_slow(evm2::bytecode::Bytecode::new_legacy(new_code));
        Ok(old_code)
    }

    #[inline]
    fn account_is_warm(&mut self, account: Address) -> bool {
        if self.state().prewarm_set().is_warm(&account) {
            return true;
        }
        self.state_mut().account_with_skip(&account, true).is_ok()
    }

    #[inline]
    fn account_is_selfdestructed(&mut self, account: Address) -> bool {
        if !self.state().prewarm_set().is_warm(&account) {
            if let Ok(acc) = self.state_mut().account_with_skip(&account, true) {
                return acc.is_destructed();
            }
        }
        if !self.state().loaded_accounts().any(|(&a, _)| a == account) {
            return false;
        }
        self.state_mut()
            .account(&account)
            .expect("loaded account is in overlay")
            .is_destructed()
    }

    #[inline]
    fn loaded_accounts(&mut self) -> Vec<(Address, bool)> {
        let addrs: Vec<Address> = self
            .state()
            .loaded_accounts()
            .map(|(&addr, _)| addr)
            .collect();
        addrs
            .into_iter()
            .map(|addr| {
                let destroyed = self
                    .state_mut()
                    .account(&addr)
                    .expect("loaded account is in overlay")
                    .is_destructed();
                (addr, destroyed)
            })
            .collect()
    }

    #[inline]
    fn account_balance_without_warming(&mut self, account: Address) -> Result<U256, Self::Error> {
        if self.account_is_selfdestructed(account) {
            return Ok(U256::ZERO);
        }
        Ok(self
            .state_mut()
            .account_info_untracked(&account)?
            .map(|info| info.balance)
            .unwrap_or_default())
    }

    #[inline]
    fn account_nonce_and_code_hash_without_warming(
        &mut self,
        account: Address,
    ) -> Result<(u64, B256), Self::Error> {
        if self.account_is_selfdestructed(account) {
            return Ok((0, KECCAK256_EMPTY));
        }
        Ok(self
            .state_mut()
            .account_info_untracked(&account)?
            .map(|info| (info.nonce, info.code_hash))
            .unwrap_or((0, KECCAK256_EMPTY)))
    }

    #[inline]
    fn account_code_hash_without_warming(&mut self, account: Address) -> Result<B256, Self::Error> {
        if self.account_is_selfdestructed(account) {
            return Ok(KECCAK256_EMPTY);
        }
        let Some(info) = self.state_mut().account_info_untracked(&account)? else {
            return Ok(KECCAK256_EMPTY);
        };
        Ok(match &info.code {
            Some(code) => {
                let bytes = code.original_bytes();
                if bytes.is_empty() {
                    KECCAK256_EMPTY
                } else {
                    keccak256(&bytes)
                }
            }
            None if info.code_hash.is_zero() => KECCAK256_EMPTY,
            None => info.code_hash,
        })
    }

    #[inline]
    fn account_code_and_hash_without_warming(
        &mut self,
        account: Address,
    ) -> Result<Option<(Bytes, B256)>, Self::Error> {
        if self.account_is_selfdestructed(account) {
            return Ok(None);
        }
        let Some(info) = self.state_mut().account_info_untracked(&account)? else {
            return Ok(Some((Bytes::new(), KECCAK256_EMPTY)));
        };
        if let Some(code) = &info.code {
            let bytes = code.original_bytes();
            let hash = if bytes.is_empty() {
                KECCAK256_EMPTY
            } else {
                keccak256(&bytes)
            };
            return Ok(Some((bytes, hash)));
        }
        if info.is_empty_code_hash() || info.code_hash.is_zero() {
            return Ok(Some((Bytes::new(), KECCAK256_EMPTY)));
        }
        let bytes = self.read_overlay_or_db_code(info.code_hash)?;
        let hash = if bytes.is_empty() {
            KECCAK256_EMPTY
        } else {
            keccak256(&bytes)
        };
        Ok(Some((bytes, hash)))
    }

    #[inline]
    fn account_code_without_warming(&mut self, account: Address) -> Result<Bytes, Self::Error> {
        if self.account_is_selfdestructed(account) {
            return Ok(Bytes::new());
        }
        let Some(info) = self.state_mut().account_info_untracked(&account)? else {
            return Ok(Bytes::new());
        };
        if let Some(code) = &info.code {
            return Ok(code.original_bytes());
        }
        if info.is_empty_code_hash() || info.code_hash.is_zero() {
            return Ok(Bytes::new());
        }
        self.read_overlay_or_db_code(info.code_hash)
    }

    #[inline]
    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytes, String> {
        if code_hash == B256::ZERO || code_hash == KECCAK256_EMPTY {
            return Ok(Bytes::new());
        }
        let addrs: Vec<Address> = self
            .state()
            .loaded_accounts()
            .map(|(&addr, _)| addr)
            .collect();
        for addr in addrs {
            let mut acc = self
                .state_mut()
                .account(&addr)
                .map_err(|e| format!("{e:?}"))?;
            if acc.is_destructed() || acc.code_hash() != code_hash {
                continue;
            }
            let bytes = acc
                .load_code()
                .map_err(|e| format!("{e:?}"))?
                .original_bytes();
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
        self.read_overlay_or_db_code(code_hash)
            .map_err(|e| format!("{e:?}"))
    }
}

trait Evm2CodeLookupExt {
    fn read_overlay_or_db_code(&mut self, code_hash: B256) -> Result<Bytes, evm2::DatabaseError>;
}

impl Evm2CodeLookupExt for evm2::Evm<'_, ArbitrumEvmTypes> {
    #[inline]
    fn read_overlay_or_db_code(&mut self, code_hash: B256) -> Result<Bytes, evm2::DatabaseError> {
        if let Some(code) = self.state().overlay_db().cache.contracts.get(&code_hash) {
            let bytes = code.original_bytes();
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
        let code = self
            .state_mut()
            .overlay_db_mut()
            .db
            .get_code_by_hash(&code_hash)?;
        let bytes = code.original_bytes();
        if !bytes.is_empty() {
            self.state_mut()
                .overlay_db_mut()
                .cache
                .contracts
                .insert(code_hash, code);
        }
        Ok(bytes)
    }
}
