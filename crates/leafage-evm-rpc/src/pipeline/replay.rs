//! The replay of historical blocks on evm2, the same for every chain: execute a block on the
//! archive state of its parent, check the result against the header and build the pipeline
//! outputs.
//!
//! A chain plugs in what is its own: the rules of its blocks through [`ReplayChain`], and how
//! its Writer writes traces and state diffs through [`OutputFormat`]. Implementing
//! [`ReplayChain`] makes it a [`PipelineChain`], for the bundle export and `trace_debankBlock`.

use super::blocks::FetchedBlock;
use super::build::{pipeline_block, pipeline_header, pipeline_transaction, receipt_envelope};
use super::chain::{
    check, ChainReplay, PipelineChain, ReplayOptions, ReplayOutput, ReplayTimings, StorageSlots,
};
use super::genesis::{genesis_output, GenesisOptions, GenesisState};
use super::types::{addr_hex, BlockFile, PipelineTransaction};
use alloy::consensus::{
    proofs::calculate_receipt_root, transaction::Recovered, EthereumTxEnvelope, ReceiptEnvelope,
    Transaction as _, TxEip4844, TxEnvelope,
};
use alloy::eips::{eip7685::Requests, Typed2718};
use alloy::primitives::{keccak256, Address, Bytes, B256, KECCAK256_EMPTY, U256};
use alloy::rpc::types::{Block as RpcBlock, BlockTransactions, Header, Transaction};
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use evm2::block::{
    bundle_state::{BundleRetention, BundleState},
    BlockState, BundleSource,
};
use evm2::bytecode::Bytecode;
use evm2::evm::{
    Cache, CacheDB, DatabaseRef, DbRef, DynDatabase, DynDatabaseRef, ExecutedTx, PendingState,
    TxStateChanges,
};
use evm2::{AccountInfo, Evm, EvmTypes, EvmTypesHost, Inspector, TxResult};
use leafage_evm_storage::{Evm2State, EvmStorageRead, EvmStorageWrapper, StateDB};
use leafage_evm_types::{BlockId, BlockInfo, BlockStorageDiff};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Instant;

/// Mismatches listed in a failed state check before it is cut short.
const MAX_REPORTED_MISMATCHES: usize = 20;

/// The rules a chain executes its blocks by.
pub(crate) trait ReplayChain: Clone + Send + Sync + 'static {
    type Evm: EvmTypes<Tx: Typed2718>;
    type Format: OutputFormat<Self::Evm>;

    /// Whether an empty account differs from an absent one in the state check and the state diff,
    /// as on Ethereum before Spurious Dragon. An archive of a chain with EIP-161 from genesis may
    /// still hold the empty accounts of the genesis alloc.
    const KEEPS_EMPTY_ACCOUNTS: bool = true;

    /// The EVM of the block, on `db`.
    fn evm<'a>(&self, header: &Header, db: impl DynDatabase + 'a) -> Evm<'a, Self::Evm>;

    /// The transaction to execute for `tx`, after transactions that used `gas_used`. Fails if
    /// the block cannot contain it. See [`ethereum_transaction`].
    fn transaction(
        &self,
        header: &Header,
        tx: &Transaction,
        gas_used: u64,
    ) -> Result<Recovered<<Self::Evm as EvmTypesHost>::Tx>>;

    /// What the chain does before the transactions.
    fn before_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<()>;

    /// Execute the transactions, by default in the order of the block. A chain overrides this to
    /// order them itself, to change state between them, or to prepare something for all of them.
    /// The gas used and the receipts are checked afterwards.
    fn execute_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<()> {
        for tx in run.transactions {
            let recovered = self.transaction(run.header(), tx, run.executed.gas_used)?;
            run.execute(tx, &recovered)?;
        }
        Ok(())
    }

    /// What the chain does after the transactions. Returns the EIP-7685 requests of a block whose
    /// header has to commit to them, `None` if there is nothing to check.
    fn after_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<Option<Requests>>;

    /// Check the receipts against the header.
    fn verify_receipts(&self, header: &Header, executed: &ExecutedTransactions) -> Result<()> {
        verify_receipts_root(header, executed)
    }

    /// The accounts of the genesis alloc, and how its outputs are built. Whether they deduplicate
    /// code is up to [`OutputFormat::DEDUPLICATE_GENESIS_CODE`].
    fn genesis(&self) -> (Vec<Address>, GenesisOptions<'static>);
}

/// How a chain's Writer writes a block down. One value lives for one block.
pub(crate) trait OutputFormat<T: EvmTypes>: Default {
    type Inspector: Inspector<T>;

    /// Whether the genesis state diff lists code that accounts share once.
    const DEDUPLICATE_GENESIS_CODE: bool = true;

    /// The inspector of one transaction.
    fn inspector(&self) -> Self::Inspector;

    /// See the state of an inspected transaction before it is committed: every account and slot it
    /// loaded, whether or not it changed them.
    fn transaction_state(&mut self, _state: TxStateChanges<'_>) {}

    /// Add the executed transaction to `file`, with its traces and events if it was inspected.
    /// `tx` is its record as [`pipeline_transaction`] builds it.
    fn add_transaction(
        &mut self,
        file: &mut BlockFile,
        tx: PipelineTransaction,
        envelope: &TxEnvelope,
        result: &TxResult<T>,
        inspector: Option<Self::Inspector>,
    ) -> Result<()>;

    /// The contracts whose storage the block changed, of a block that was inspected.
    fn storage_contracts(&self, changes: &BundleState) -> Vec<Address>;

    /// The state diff of the block, without its hashes. `parent` lists the storage an account had
    /// before the block, which `changes` does not hold for an account the block destroys.
    fn state_diff(
        &self,
        changes: BundleState,
        parent: &dyn StorageSlots,
    ) -> Result<BlockStorageDiff>;
}

/// The transactions of a block, once executed.
#[derive(Default)]
pub(crate) struct ExecutedTransactions {
    pub gas_used: u64,
    pub receipts: Vec<ReceiptEnvelope>,
}

/// A block being replayed, as the rules of its chain see it.
pub(crate) struct BlockRun<'a, C: ReplayChain> {
    pub evm: Evm<'a, C::Evm>,
    /// The changes of the block so far. What [`Self::execute`] and [`Self::set_account`] do not
    /// record goes in through [`commit`].
    pub state: BlockState,
    pub block: &'a FetchedBlock,
    pub transactions: &'a [Transaction],
    /// The header of the block before.
    pub parent: &'a Header,
    /// The archive state after the block, opened when first read.
    pub post_state: &'a dyn DynDatabaseRef,
    pub executed: ExecutedTransactions,
    format: C::Format,
    file: BlockFile,
    traces: bool,
}

impl<'a, C: ReplayChain> BlockRun<'a, C> {
    pub(crate) fn header(&self) -> &'a Header {
        &self.block.block.header
    }

    /// Execute `recovered`, the transaction `tx` of the block, and record its results after those
    /// of the transactions executed before.
    pub(crate) fn execute(
        &mut self,
        tx: &Transaction,
        recovered: &Recovered<<C::Evm as EvmTypesHost>::Tx>,
    ) -> Result<()> {
        self.execute_at(self.executed.receipts.len(), tx, recovered)
    }

    /// [`Self::execute`] with `index` as the transaction index of the record.
    pub(crate) fn execute_at(
        &mut self,
        index: usize,
        tx: &Transaction,
        recovered: &Recovered<<C::Evm as EvmTypesHost>::Tx>,
    ) -> Result<()> {
        let envelope = tx.inner.inner();
        let mut inspector = self.traces.then(|| self.format.inspector());
        let outcome = match &mut inspector {
            Some(inspector) => self.evm.transact_with_inspector(recovered, inspector),
            None => self.evm.transact(recovered),
        };
        let outcome =
            outcome.map_err(|err| anyhow!("transaction {}: {err:?}", envelope.tx_hash()))?;
        if self.traces {
            self.format.transaction_state(outcome.changes());
        }
        let result = commit(outcome, &mut self.state);
        let executed = &mut self.executed;
        executed.gas_used = executed
            .gas_used
            .checked_add(result.tx_gas_used())
            .context("cumulative gas overflow")?;
        executed.receipts.push(receipt_envelope(
            envelope.tx_type(),
            &result,
            executed.gas_used,
        ));
        let record = pipeline_transaction(
            envelope,
            tx.inner.signer(),
            &result,
            envelope.effective_gas_price(self.header().base_fee_per_gas),
            index,
        );
        self.format
            .add_transaction(&mut self.file, record, envelope, &result, inspector)
    }

    /// The changes of the block and every account and slot it read or wrote, as they are after
    /// the block, with what goes into the outputs.
    fn finish(mut self) -> (BundleState, Cache, C::Format, BlockFile) {
        let touched = std::mem::take(&mut self.evm.overlay_db_mut().cache);
        let retention = BundleRetention::PlainState;
        let changes = self.state.into_bundle_with_retention(retention);
        (changes, touched, self.format, self.file)
    }
}

impl<C: ReplayChain> BlockRun<'_, C> {
    /// Change an account outside the EVM; `None` deletes it. An empty account stays: where EIP-161
    /// removes those, pass `None`. New code goes into `info.code`, its hash alone loses it.
    pub(crate) fn set_account(
        &mut self,
        address: Address,
        info: Option<AccountInfo>,
    ) -> Result<()> {
        let before = self.evm.read_account_info(&address)?;
        if before.is_none() && info.is_some() {
            // It starts without storage, whatever the archive still holds at its address.
            let storage = &mut self.evm.overlay_db_mut().cache.storage;
            storage.entry(address).or_default().wipe();
        }
        let mut write = PendingState::default();
        write.insert_account(address, before, info);
        self.write(&write);
        Ok(())
    }

    /// Change a storage slot of an existing account outside the EVM.
    pub(crate) fn set_storage(&mut self, address: Address, slot: U256, value: U256) -> Result<()> {
        let info = self.evm.read_account_info(&address)?;
        ensure!(info.is_some(), "no account {address} to set storage of");
        let before = self.evm.overlay_db_mut().get_storage(&address, &slot)?;
        let mut write = PendingState::default();
        write.insert_account(address, info.clone(), info);
        write.insert_storage(address, slot, before, value);
        self.write(&write);
        Ok(())
    }

    /// The EVM executes on its own state, so a write has to reach both.
    fn write(&mut self, write: &PendingState) {
        for changes in write.account_changes() {
            self.state.commit_account_changes(changes, None);
        }
        self.evm.overlay_db_mut().commit_pending(write);
    }
}

/// An archive state that is opened when it is first read.
pub(crate) struct ArchiveState<D> {
    open: Box<dyn Fn() -> Result<D> + Send>,
    state: OnceCell<D>,
}

/// Why an [`ArchiveState`] could not be opened or read.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct ArchiveError(#[from] anyhow::Error);

impl<D> ArchiveState<D> {
    pub(crate) fn new(open: impl Fn() -> Result<D> + Send + 'static) -> Self {
        Self {
            open: Box::new(open),
            state: OnceCell::new(),
        }
    }

    fn get(&self) -> Result<&D> {
        if let Some(state) = self.state.get() {
            return Ok(state);
        }
        let state = (self.open)()?;
        Ok(self.state.get_or_init(|| state))
    }
}

impl<D: DatabaseRef> DatabaseRef for ArchiveState<D> {
    type Error = ArchiveError;

    fn get_account(&self, address: &Address) -> Result<Option<AccountInfo>, ArchiveError> {
        let info = self.get()?.get_account(address);
        Ok(info.map_err(anyhow::Error::from)?)
    }

    fn get_code_by_hash(&self, code_hash: &B256) -> Result<Bytecode, ArchiveError> {
        let code = self.get()?.get_code_by_hash(code_hash);
        Ok(code.map_err(anyhow::Error::from)?)
    }

    fn get_storage(&self, address: &Address, slot: &U256) -> Result<U256, ArchiveError> {
        let value = self.get()?.get_storage(address, slot);
        Ok(value.map_err(anyhow::Error::from)?)
    }

    fn get_block_hash(&self, number: &U256) -> Result<B256, ArchiveError> {
        let hash = self.get()?.get_block_hash(number);
        Ok(hash.map_err(anyhow::Error::from)?)
    }
}

impl<D: StateDB<Evm2State>> StorageSlots for ArchiveState<D> {
    fn storage_slots(&self, address: Address) -> Result<Option<Vec<(B256, U256)>>> {
        Ok(self.get()?.storage_slots(keccak256(address))?)
    }
}

/// [`ReplayChain::transaction`] by Ethereum's rules.
pub(crate) fn ethereum_transaction<Tx: From<evm2::ethereum::TxEnvelope>>(
    header: &Header,
    tx: &Transaction,
    gas_used: u64,
) -> Result<Recovered<Tx>> {
    let envelope = tx.inner.inner();
    ensure!(
        envelope.gas_limit() <= header.gas_limit.saturating_sub(gas_used),
        "transaction {} gas limit exceeds remaining block gas",
        envelope.tx_hash()
    );
    let tx_envelope = EthereumTxEnvelope::<TxEip4844>::from(envelope.clone());
    Ok(Recovered::new_unchecked(
        evm2::ethereum::TxEnvelope::from(tx_envelope).into(),
        tx.inner.signer(),
    ))
}

/// Accept the changes of a transaction or system call and record them in the block.
pub(crate) fn commit<T: EvmTypes>(
    executed: ExecutedTx<'_, '_, T>,
    state: &mut BlockState,
) -> TxResult<T> {
    for changes in executed.account_changes() {
        state.commit_account_changes(changes, None);
    }
    executed.commit()
}

/// One block for a [`Replayer`].
pub(crate) struct ReplayBlock<D> {
    /// The header of the block before.
    pub parent: Header,
    /// State after the block, for the state check and the rules of the chain.
    pub post_state: ArchiveState<D>,
    /// The storage accounts have after the block, for the state check of those it destroys.
    pub post_slots: Box<dyn StorageSlots + Send>,
    /// State before the block, for the storage of the accounts it destroys.
    pub parent_state: Box<dyn StorageSlots + Send>,
    pub block: FetchedBlock,
}

/// Replays consecutive blocks on one state. The state the replay builds carries over from one
/// block to the next, so a key is read from the archive only the first time it is touched.
pub(crate) struct Replayer<C, D: DatabaseRef> {
    chain: C,
    /// `None` after a failed replay, which leaves the state unusable.
    db: Option<CacheDB<DbRef<D>>>,
    options: ReplayOptions,
}

impl<C: ReplayChain, D: DatabaseRef> Replayer<C, D> {
    /// Start after the block whose state is `parent_state`.
    pub(crate) fn new(chain: C, parent_state: D, options: ReplayOptions) -> Self {
        Self {
            chain,
            db: Some(CacheDB::new(DbRef::new(parent_state))),
            options,
        }
    }

    /// Continue on `state`, the state after the last block replayed, dropping the cached
    /// accounts and slots. Contract code, immutable for its hash, is kept.
    pub(crate) fn rebase(&mut self, state: D) {
        let mut db = CacheDB::new(DbRef::new(state));
        if let Some(old) = self.db.take() {
            db.cache.contracts = old.cache.contracts;
        }
        self.db = Some(db);
    }

    /// Replay the block after the last one replayed.
    pub(crate) fn replay(&mut self, input: ReplayBlock<D>) -> Result<ReplayOutput> {
        let mut db = self.db.take().context("an earlier replay failed")?;
        let ReplayBlock {
            parent,
            post_state,
            post_slots,
            parent_state,
            block,
        } = input;
        let post_state = DbRef::new(post_state);
        let header = &block.block.header;
        let number = header.number;
        let BlockTransactions::Full(transactions) = &block.block.transactions else {
            bail!("block {number} was returned without transaction bodies");
        };
        let strict = self.options.strict;
        let mut timings = ReplayTimings::default();

        let started = Instant::now();
        let mut run = BlockRun::<C> {
            evm: self.chain.evm(header, &mut db),
            state: BlockState::new(),
            block: &block,
            transactions,
            parent: &parent,
            post_state: &post_state,
            executed: ExecutedTransactions::default(),
            format: C::Format::default(),
            file: BlockFile {
                block: pipeline_block(header),
                ..Default::default()
            },
            traces: self.options.traces,
        };
        self.chain.before_transactions(&mut run)?;
        self.chain.execute_transactions(&mut run)?;
        timings.execute = started.elapsed();

        let started = Instant::now();
        ensure!(
            run.executed.receipts.len() == transactions.len(),
            "block {number}: executed {} of {} transactions",
            run.executed.receipts.len(),
            transactions.len()
        );
        check(strict, verify_gas_used(header, &run.executed))?;
        check(strict, self.chain.verify_receipts(header, &run.executed))?;
        timings.verify = started.elapsed();

        let started = Instant::now();
        let requests = self.chain.after_transactions(&mut run)?;
        let (mut changes, touched, format, mut file) = run.finish();
        // Contracts the block created start without storage, whatever the archive still holds at
        // their address. The changes only say so of destroyed accounts.
        for (address, _) in touched.storage.iter().filter(|(_, s)| s.wiped) {
            db.cache.storage.entry(*address).or_default().wipe();
        }
        db.commit_source(&BundleSource(&changes));
        if !C::KEEPS_EMPTY_ACCOUNTS {
            for account in changes.state.values_mut() {
                account.info.take_if(|info| is_empty(info));
                account.original_info.take_if(|info| is_empty(info));
            }
        }
        timings.execute += started.elapsed();

        let started = Instant::now();
        if let Some(requests) = requests {
            check(strict, verify_requests(header, &requests))?;
        }
        if self.options.check_state {
            let post = post_state.inner();
            let result = verify_state(
                &changes,
                &touched,
                post,
                post_slots.as_ref(),
                C::KEEPS_EMPTY_ACCOUNTS,
            )?;
            check(strict, result)?;
        }
        timings.verify += started.elapsed();

        let started = Instant::now();
        if self.options.traces {
            file.storage_contracts = format
                .storage_contracts(&changes)
                .iter()
                .map(addr_hex)
                .collect();
        }
        let state_diff = if !self.options.state_diff {
            None
        } else if header.state_root == parent.state_root {
            Some(Bytes::new())
        } else {
            let mut diff = format.state_diff(changes, parent_state.as_ref())?;
            diff.hash = header.state_root;
            diff.parent_hash = parent.state_root;
            Some(alloy::rlp::encode(diff).into())
        };
        timings.diff = started.elapsed();
        self.db = Some(db);
        Ok(ReplayOutput {
            block_file: file,
            header: pipeline_header(&block.block),
            state_diff,
            timings,
        })
    }
}

fn verify_gas_used(header: &Header, executed: &ExecutedTransactions) -> Result<()> {
    ensure!(
        executed.gas_used == header.gas_used,
        "block {} gasUsed: replay {}, header {}",
        header.number,
        executed.gas_used,
        header.gas_used
    );
    Ok(())
}

pub(crate) fn verify_receipts_root(header: &Header, executed: &ExecutedTransactions) -> Result<()> {
    let root = calculate_receipt_root(&executed.receipts);
    ensure!(
        root == header.receipts_root,
        "block {} receiptsRoot: replay {root}, header {}",
        header.number,
        header.receipts_root
    );
    Ok(())
}

fn verify_requests(header: &Header, requests: &Requests) -> Result<()> {
    let hash = requests.requests_hash();
    ensure!(
        header.requests_hash == Some(hash),
        "block {} requestsHash: replay {hash}, header {:?}",
        header.number,
        header.requests_hash
    );
    Ok(())
}

/// Every account and slot in `changes` or `touched` must be what `post` holds. Those in `touched`
/// that did not change show writes the replay missed. The outer error is a
/// failed read of `post`, which says nothing about the replay.
///
/// A destroyed account must not hold any other slot in `post_slots`, if that can list them.
/// Without `keep_empty`, an empty account counts as absent.
fn verify_state<D: DatabaseRef>(
    changes: &BundleState,
    touched: &Cache,
    post: &D,
    post_slots: &dyn StorageSlots,
    keep_empty: bool,
) -> Result<Result<()>> {
    let mut mismatches = Vec::new();
    let addresses: BTreeSet<_> = (changes.state.keys())
        .chain(touched.accounts.keys())
        .chain(touched.storage.keys())
        .collect();
    for address in addresses {
        let account = changes.state.get(address);
        let storage = touched.storage.get(address);
        let info = match account {
            Some(account) => Some(live(&account.info, keep_empty)),
            None => (touched.accounts.get(address)).map(|info| live(info, keep_empty)),
        };
        if let Some(info) = info {
            let actual = post
                .get_account(address)
                .with_context(|| format!("post account {address}"))?;
            match (info, live(&actual, keep_empty)) {
                (None, None) => {}
                (Some(a), Some(b))
                    if a.balance == b.balance
                        && a.nonce == b.nonce
                        && normalize_code_hash(a.code_hash) == normalize_code_hash(b.code_hash) => {
                }
                _ => mismatches.push(format!(
                    "account {address}: replay {info:?}, archive {actual:?}"
                )),
            }
        }
        // The storage of an account that is gone, or that only existed within the block, does not
        // count.
        let gone = match info {
            Some(info) => info.is_none(),
            None => storage.is_some_and(|storage| storage.wiped),
        };
        if gone {
            continue;
        }
        // A contract created and destroyed within the block, then touched into an empty account
        // (before Spurious Dragon), may keep the slots its constructor wrote in the archive.
        // Without code no one reads them, so only the slots the replay left non-zero count.
        let unreadable = account.is_some_and(|account| {
            let code_hash = account.info.as_ref().map(|info| info.code_hash);
            account.was_destroyed()
                && code_hash.is_some_and(|hash| normalize_code_hash(hash) == KECCAK256_EMPTY)
        });
        let changed = account.into_iter().flat_map(|account| &account.storage);
        let slots: BTreeMap<_, _> = (storage.into_iter().flat_map(|storage| &storage.slots))
            .map(|(slot, value)| (*slot, *value))
            .chain(changed.map(|(slot, value)| (*slot, value.present_value())))
            .collect();
        if !unreadable && account.is_some_and(|account| account.was_destroyed()) {
            let known: HashSet<_> = slots
                .keys()
                .map(|slot| keccak256(slot.to_be_bytes::<32>()))
                .collect();
            let actual = post_slots.storage_slots(*address)?.unwrap_or_default();
            for (hash, value) in actual {
                if !known.contains(&hash) {
                    mismatches.push(format!(
                        "storage {address}[hash {hash}]: cleared by the replay, archive {value:#x}"
                    ));
                }
            }
        }
        for (slot, value) in slots {
            if unreadable && value.is_zero() {
                continue;
            }
            let actual = post
                .get_storage(address, &slot)
                .with_context(|| format!("post storage {address}[{slot:#x}]"))?;
            if actual != value {
                mismatches.push(format!(
                    "storage {address}[{slot:#x}]: replay {value:#x}, archive {actual:#x}"
                ));
            }
        }
    }
    if mismatches.is_empty() {
        return Ok(Ok(()));
    }
    let total = mismatches.len();
    mismatches.truncate(MAX_REPORTED_MISMATCHES);
    Ok(Err(anyhow!(
        "replayed state differs from the archive in {total} places: {}",
        mismatches.join("; ")
    )))
}

/// `info` if it counts as an account.
fn live(info: &Option<AccountInfo>, keep_empty: bool) -> Option<&AccountInfo> {
    info.as_ref().filter(|info| keep_empty || !is_empty(info))
}

/// Whether EIP-161 counts the account as empty.
fn is_empty(info: &AccountInfo) -> bool {
    info.balance.is_zero()
        && info.nonce == 0
        && normalize_code_hash(info.code_hash) == KECCAK256_EMPTY
}

/// An archive may hold a zero code hash for an account without code.
pub(crate) fn normalize_code_hash(code_hash: B256) -> B256 {
    if code_hash.is_zero() {
        KECCAK256_EMPTY
    } else {
        code_hash
    }
}

type State<DB> = EvmStorageWrapper<<DB as EvmStorageRead<Evm2State>>::StateDB>;

impl<C, DB> PipelineChain<DB> for C
where
    C: ReplayChain,
    DB: EvmStorageRead<Evm2State> + Send + Sync + 'static,
    DB::StateDB: Send + 'static,
{
    type Replay = ArchiveReplay<C, DB>;

    fn start(
        &self,
        db: &Arc<DB>,
        parent: &BlockInfo,
        options: ReplayOptions,
    ) -> Result<ArchiveReplay<C, DB>> {
        let state = archive_state(db.as_ref(), parent.header.number, parent.header.hash)?;
        Ok(ArchiveReplay {
            db: db.clone(),
            replayer: Replayer::new(self.clone(), state, options),
            parent: parent.header.clone(),
        })
    }

    fn genesis(
        &self,
        db: &Arc<DB>,
        info: &BlockInfo,
        block: &RpcBlock,
        options: ReplayOptions,
    ) -> Result<ReplayOutput> {
        let state = archive_state(db.as_ref(), info.header.number, info.header.hash)?;
        let (alloc, mut genesis) = ReplayChain::genesis(self);
        genesis.deduplicate_code = C::Format::DEDUPLICATE_GENESIS_CODE;
        genesis_output(&alloc, &GenesisState(&state), block, options, genesis)
    }
}

/// A [`Replayer`] on the states of an archive.
pub(crate) struct ArchiveReplay<C, DB: EvmStorageRead<Evm2State>> {
    db: Arc<DB>,
    replayer: Replayer<C, State<DB>>,
    /// The header of the last block replayed.
    parent: Header,
}

impl<C, DB> ChainReplay for ArchiveReplay<C, DB>
where
    C: ReplayChain,
    DB: EvmStorageRead<Evm2State> + Send + Sync + 'static,
    DB::StateDB: Send + 'static,
{
    fn replay(&mut self, info: &BlockInfo, block: FetchedBlock) -> Result<ReplayOutput> {
        let header = block.block.header.clone();
        let (db, number, hash) = (self.db.clone(), info.header.number, info.header.hash);
        let slots_after = |hash: B256| {
            let db = self.db.clone();
            Box::new(ArchiveState::new(move || {
                db.state_at(BlockId::Hash(hash.into()))?
                    .with_context(|| format!("the state of block {hash} is not in the archive"))
            }))
        };
        let post_slots = slots_after(info.header.hash);
        let parent_state = slots_after(info.header.parent_hash);
        let output = self.replayer.replay(ReplayBlock {
            parent: self.parent.clone(),
            post_state: ArchiveState::new(move || archive_state(db.as_ref(), number, hash)),
            post_slots,
            parent_state,
            block,
        })?;
        self.parent = header;
        Ok(output)
    }

    fn rebase(&mut self, info: &BlockInfo) -> Result<()> {
        let (number, hash) = (info.header.number, info.header.hash);
        self.replayer
            .rebase(archive_state(self.db.as_ref(), number, hash)?);
        self.parent = info.header.clone();
        Ok(())
    }
}

/// The archive state after the block: no OVM, slot keys hashed as they are.
fn archive_state<DB>(db: &DB, number: u64, hash: B256) -> Result<State<DB>>
where
    DB: EvmStorageRead<Evm2State>,
{
    let state = db
        .state_at(BlockId::Hash(hash.into()))
        .map_err(|err| anyhow!("state of block {number}: {err}"))?
        .ok_or_else(|| anyhow!("the state of block {number} is not in the archive"))?;
    Ok(EvmStorageWrapper::new(state))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy::consensus::{Signed, TxLegacy};
    use alloy::eips::eip7685::EMPTY_REQUESTS_HASH;
    use alloy::primitives::{bytes, Signature, TxKind};
    use alloy::rpc::types::TransactionInfo;
    use evm2::block::bundle_state::{AccountStatus, BundleAccount, StorageSlot};
    use evm2::env::BlockEnvExt;
    use evm2::ethereum::ethereum_tx_registry;
    use evm2::{BaseEvmTypes, Precompiles, SpecId};
    use evm2_inspectors::tracing::{TracingInspector, TracingInspectorConfig};
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Accounts without code or storage.
    #[derive(Clone, Debug, Default)]
    pub(crate) struct Accounts(pub BTreeMap<Address, AccountInfo>);

    impl DatabaseRef for Accounts {
        type Error = Infallible;

        fn get_account(&self, address: &Address) -> Result<Option<AccountInfo>, Infallible> {
            Ok(self.0.get(address).cloned())
        }

        fn get_code_by_hash(&self, _: &B256) -> Result<Bytecode, Infallible> {
            Ok(Bytecode::default())
        }

        fn get_storage(&self, _: &Address, _: &U256) -> Result<U256, Infallible> {
            Ok(U256::ZERO)
        }

        fn get_block_hash(&self, _: &U256) -> Result<B256, Infallible> {
            Ok(B256::ZERO)
        }
    }

    /// They have no storage to list.
    impl StorageSlots for Accounts {
        fn storage_slots(&self, _: Address) -> Result<Option<Vec<(B256, U256)>>> {
            Ok(Some(vec![]))
        }
    }

    /// [`Accounts`] that all hold `slot_1` in storage slot 1, unless they are `broken`.
    #[derive(Clone, Debug, Default)]
    struct TestState {
        accounts: Accounts,
        slot_1: u64,
        broken: bool,
    }

    impl DatabaseRef for TestState {
        type Error = std::fmt::Error;

        fn get_account(&self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
            if self.broken {
                return Err(std::fmt::Error);
            }
            Ok(self.accounts.0.get(address).cloned())
        }

        fn get_code_by_hash(&self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
            let mut accounts = self.accounts.0.values();
            let account = accounts.find(|account| account.code_hash == *code_hash);
            Ok(account.and_then(|a| a.code.clone()).unwrap_or_default())
        }

        fn get_storage(&self, _: &Address, slot: &U256) -> Result<U256, Self::Error> {
            let value = if *slot == U256::from(1) {
                self.slot_1
            } else {
                0
            };
            Ok(U256::from(value))
        }

        fn get_block_hash(&self, _: &U256) -> Result<B256, Self::Error> {
            Ok(B256::ZERO)
        }
    }

    /// Ethereum without anything around its transactions.
    #[derive(Clone)]
    struct TestChain;

    impl ReplayChain for TestChain {
        type Evm = BaseEvmTypes;
        type Format = TestFormat;

        fn evm<'a>(&self, header: &Header, db: impl DynDatabase + 'a) -> Evm<'a, BaseEvmTypes> {
            let spec = SpecId::OSAKA;
            let block = BlockEnvExt {
                number: U256::from(header.number),
                gas_limit: U256::from(header.gas_limit),
                ..Default::default()
            };
            let precompiles = Precompiles::base(spec);
            Evm::new(spec, block, ethereum_tx_registry(spec), db, precompiles)
        }

        fn transaction(
            &self,
            header: &Header,
            tx: &Transaction,
            gas_used: u64,
        ) -> Result<Recovered<evm2::ethereum::TxEnvelope>> {
            ethereum_transaction(header, tx, gas_used)
        }

        fn before_transactions(&self, _: &mut BlockRun<'_, Self>) -> Result<()> {
            Ok(())
        }

        fn after_transactions(&self, _: &mut BlockRun<'_, Self>) -> Result<Option<Requests>> {
            Ok(Some(Requests::default()))
        }

        fn genesis(&self) -> (Vec<Address>, GenesisOptions<'static>) {
            Default::default()
        }
    }

    /// Lists the changed accounts, and those whose storage was only read, as storage contracts.
    #[derive(Default)]
    struct TestFormat(Vec<Address>);

    impl OutputFormat<BaseEvmTypes> for TestFormat {
        type Inspector = TracingInspector;

        fn inspector(&self) -> TracingInspector {
            TracingInspector::new(TracingInspectorConfig::default_parity())
        }

        fn transaction_state(&mut self, state: TxStateChanges<'_>) {
            for account in state.account_changes() {
                if !account.is_changed() && !account.storage.slots.is_empty() {
                    self.0.push(account.address);
                }
            }
        }

        fn add_transaction(
            &mut self,
            file: &mut BlockFile,
            tx: PipelineTransaction,
            _: &TxEnvelope,
            _: &TxResult<BaseEvmTypes>,
            inspector: Option<TracingInspector>,
        ) -> Result<()> {
            if let Some(inspector) = inspector {
                assert_eq!(inspector.into_traces().into_nodes().len(), 1);
            }
            file.txs.push(tx);
            Ok(())
        }

        fn storage_contracts(&self, changes: &BundleState) -> Vec<Address> {
            changes.state.keys().chain(&self.0).copied().collect()
        }

        fn state_diff(&self, _: BundleState, _: &dyn StorageSlots) -> Result<BlockStorageDiff> {
            Ok(Default::default())
        }
    }

    const SENDER: Address = Address::repeat_byte(1);
    const RECEIVER: Address = Address::repeat_byte(2);
    const OPTIONS: ReplayOptions = ReplayOptions {
        strict: true,
        check_state: false,
        state_diff: true,
        traces: true,
    };

    fn account(nonce: u64, balance: u64) -> AccountInfo {
        AccountInfo {
            nonce,
            balance: U256::from(balance),
            ..Default::default()
        }
    }

    /// The state after `transfers` of 1 wei from an account that had 10.
    fn state_after(transfers: u64) -> Accounts {
        let mut accounts = BTreeMap::from([(SENDER, account(transfers, 10 - transfers))]);
        if transfers > 0 {
            accounts.insert(RECEIVER, account(0, transfers));
        }
        Accounts(accounts)
    }

    /// Block `number`, whose one transaction is transfer `number`.
    fn block(number: u64) -> ReplayBlock<Accounts> {
        block_of(
            number,
            TxLegacy {
                nonce: number - 1,
                gas_limit: 21_000,
                to: TxKind::Call(RECEIVER),
                value: U256::from(1),
                ..Default::default()
            },
        )
    }

    /// Block `number` with the transaction `tx`, whose header expects a transfer.
    fn block_of<D>(number: u64, tx: TxLegacy) -> ReplayBlock<D> {
        let hash = B256::with_last_byte(number as u8);
        let signed = Signed::new_unchecked(tx, Signature::test_signature(), hash);
        let tx = Transaction::from_transaction(
            Recovered::new_unchecked(TxEnvelope::Legacy(signed), SENDER),
            TransactionInfo::default(),
        );
        let receipt = TxResult::<BaseEvmTypes> {
            status: true,
            total_gas_spent: 21_000,
            ..Default::default()
        };
        let mut block: RpcBlock = Default::default();
        block.header.number = number;
        block.header.gas_limit = 30_000;
        block.header.gas_used = 21_000;
        block.header.receipts_root =
            calculate_receipt_root(&[receipt_envelope(Default::default(), &receipt, 21_000)]);
        block.header.requests_hash = Some(EMPTY_REQUESTS_HASH);
        block.header.state_root = B256::repeat_byte(number as u8);
        block.transactions = BlockTransactions::Full(vec![tx]);
        ReplayBlock {
            parent: Header::default(),
            post_state: ArchiveState::new(|| bail!("no post-state")),
            post_slots: Box::new(Accounts::default()),
            parent_state: Box::new(Accounts::default()),
            block: FetchedBlock {
                block,
                ommers: vec![],
            },
        }
    }

    #[test]
    fn state_carries_over_until_rebase() {
        let mut replay = Replayer::new(TestChain, state_after(0), OPTIONS);
        for number in 1..=2 {
            let output = replay.replay(block(number)).unwrap();
            assert_eq!(output.block_file.txs.len(), 1);
            assert!(output.block_file.txs[0].status);
            assert_eq!(output.block_file.txs[0].gas_used, 21_000);
            assert_eq!(output.block_file.storage_contracts.len(), 2);
            assert!(!output.state_diff.unwrap().is_empty());
        }
        replay.rebase(state_after(4));
        replay.replay(block(5)).unwrap();
        // The state has seen five transfers, so the third one is stale.
        assert!(replay.replay(block(3)).is_err());
        let err = replay.replay(block(6)).err().unwrap();
        assert_eq!(err.to_string(), "an earlier replay failed");
    }

    #[test]
    fn the_block_gas_limit_bounds_the_transactions() {
        let mut input = block(1);
        input.block.block.header.gas_limit = 20_999;
        let mut replay = Replayer::new(TestChain, state_after(0), OPTIONS);
        let err = replay.replay(input).err().unwrap().to_string();
        assert!(err.contains("exceeds remaining block gas"), "{err}");
    }

    #[test]
    fn only_a_strict_replay_fails_on_a_wrong_header() {
        let wrong = Some(B256::ZERO);
        let right = Some(EMPTY_REQUESTS_HASH);
        for (gas_used, receipts_root, requests_hash, expected) in [
            (1, None, right, "gasUsed: replay 21000, header 1"),
            (21_000, wrong, right, "receiptsRoot: replay"),
            (21_000, None, wrong, "requestsHash: replay"),
            (21_000, None, None, "requestsHash: replay"),
        ] {
            for strict in [true, false] {
                let mut input = block(1);
                let header = &mut input.block.block.header;
                header.gas_used = gas_used;
                header.receipts_root = receipts_root.unwrap_or(header.receipts_root);
                header.requests_hash = requests_hash;
                let options = ReplayOptions { strict, ..OPTIONS };
                let result = Replayer::new(TestChain, state_after(0), options).replay(input);
                assert_eq!(result.is_err(), strict);
                if let Err(err) = result {
                    assert!(err.to_string().contains(expected), "{err}");
                }
            }
        }
    }

    #[test]
    fn state_check_compares_the_changed_accounts() {
        let options = ReplayOptions {
            check_state: true,
            ..OPTIONS
        };
        let replay = |post_state| {
            let mut input = block(1);
            if let Some(post_state) = post_state {
                input.post_state = ArchiveState::new(move || Ok(Accounts::clone(&post_state)));
            }
            Replayer::new(TestChain, state_after(0), options)
                .replay(input)
                .map(|_| ())
                .map_err(|err| format!("{err:#}"))
        };
        assert_eq!(replay(Some(state_after(1))), Ok(()));
        let err = replay(None).unwrap_err();
        assert!(err.ends_with("no post-state"), "{err}");
        let err = replay(Some(state_after(2))).unwrap_err();
        assert!(err.contains("in 2 places: account 0x01"), "{err}");
    }

    #[test]
    fn a_failed_read_fails_the_state_check_of_a_lenient_replay_too() {
        let options = ReplayOptions {
            strict: false,
            check_state: true,
            ..OPTIONS
        };
        for (broken, transfers) in [(false, 2), (true, 1)] {
            let state = |transfers, broken| TestState {
                accounts: state_after(transfers),
                broken,
                ..Default::default()
            };
            let transfer = TxLegacy {
                gas_limit: 21_000,
                to: TxKind::Call(RECEIVER),
                value: U256::from(1),
                ..Default::default()
            };
            let mut input = block_of(1, transfer);
            let post_state = state(transfers, broken);
            input.post_state = ArchiveState::new(move || Ok(post_state.clone()));
            let result = Replayer::new(TestChain, state(0, false), options).replay(input);
            assert_eq!(result.is_err(), broken);
        }
    }

    #[test]
    fn a_created_contract_never_reads_storage_the_archive_kept() {
        // The archive holds 7 in slot 1. The contract copies slot 1 to slot 0.
        let state = TestState {
            accounts: state_after(0),
            slot_1: 7,
            broken: false,
        };
        let options = ReplayOptions {
            strict: false,
            ..OPTIONS
        };
        let contract = SENDER.create(0);
        let create = TxLegacy {
            gas_limit: 100_000,
            to: TxKind::Create,
            input: bytes!("656001546000556000526006601af3"),
            ..Default::default()
        };
        let call = TxLegacy {
            nonce: 1,
            gas_limit: 100_000,
            to: TxKind::Call(contract),
            ..Default::default()
        };
        let mut replay = Replayer::new(TestChain, state, options);
        for (number, tx) in [(1, create), (2, call)] {
            let mut input = block_of(number, tx);
            input.block.block.header.gas_limit = 100_000;
            let file = replay.replay(input).unwrap().block_file;
            assert!(file.txs[0].status);
            if number == 2 {
                // Two PUSH1 and a cold SLOAD, then an SSTORE that writes 0 over 0.
                assert_eq!(file.txs[0].gas_used, 21_000 + 6 + 2_100 + 2_200);
            }
        }
    }

    #[test]
    fn state_check_compares_the_slots_that_did_not_change() {
        // The contract reads slot 1, which the archive changes in the block.
        let mut accounts = state_after(0);
        let code = Bytecode::new_raw(bytes!("600154"));
        let contract = AccountInfo::default().with_nonce(1).with_code(code);
        accounts.0.insert(CONTRACT, contract);
        let state = |nonce, slot_1| {
            let mut accounts = accounts.clone();
            accounts.0.get_mut(&SENDER).unwrap().nonce = nonce;
            TestState {
                accounts,
                slot_1,
                broken: false,
            }
        };
        let call = TxLegacy {
            gas_limit: 30_000,
            to: TxKind::Call(CONTRACT),
            ..Default::default()
        };
        for (slot_1, same) in [(7, true), (8, false)] {
            let mut input = block_of(1, call.clone());
            // PUSH1 and a cold SLOAD.
            let header = &mut input.block.block.header;
            header.gas_used = 23_103;
            let receipt = TxResult::<BaseEvmTypes> {
                status: true,
                total_gas_spent: 23_103,
                ..Default::default()
            };
            header.receipts_root =
                calculate_receipt_root(&[receipt_envelope(Default::default(), &receipt, 23_103)]);
            let after = state(1, slot_1);
            input.post_state = ArchiveState::new(move || Ok(after.clone()));
            let options = ReplayOptions {
                check_state: true,
                ..OPTIONS
            };
            let result = Replayer::new(TestChain, state(0, 7), options).replay(input);
            let err = result.err().map(|err| err.to_string());
            assert_eq!(err.is_none(), same, "{err:?}");
            if let Some(err) = err {
                assert!(err.contains("in 1 places: storage 0x0303"), "{err}");
            }
        }
    }

    #[test]
    fn state_check_compares_the_accounts_that_did_not_change() {
        // Reading the receiver, or giving back what it got, leaves it out of the changes.
        let archive = |balance: u64| Accounts([(RECEIVER, account(0, balance))].into());
        let mut touched = Cache::default();
        touched.accounts.insert(RECEIVER, Some(account(0, 3)));
        let check = |post: &Accounts| {
            let result = verify_state(
                &BundleState::default(),
                &touched,
                post,
                &Accounts::default(),
                true,
            );
            result.unwrap().map_err(|err| err.to_string())
        };
        assert_eq!(check(&archive(3)), Ok(()));
        let err = check(&archive(4)).unwrap_err();
        assert!(err.contains("in 1 places: account 0x0202"), "{err}");
    }

    /// Has rules around and between its transactions, see `execute_transactions`.
    #[derive(Clone)]
    struct OwnOrderChain;

    /// Reads its slot 0.
    const CONTRACT: Address = Address::repeat_byte(3);

    impl ReplayChain for OwnOrderChain {
        type Evm = BaseEvmTypes;
        type Format = TestFormat;

        fn evm<'a>(&self, header: &Header, db: impl DynDatabase + 'a) -> Evm<'a, BaseEvmTypes> {
            TestChain.evm(header, db)
        }

        fn transaction(
            &self,
            header: &Header,
            tx: &Transaction,
            gas_used: u64,
        ) -> Result<Recovered<evm2::ethereum::TxEnvelope>> {
            TestChain.transaction(header, tx, gas_used)
        }

        fn before_transactions(&self, _: &mut BlockRun<'_, Self>) -> Result<()> {
            Ok(())
        }

        /// The last transaction first. Then, in the first block from second 10 on, the contract
        /// gets the code it has after the block, and 5 in slot 0. No transaction in second 0.
        fn execute_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<()> {
            let now = run.header().timestamp;
            let Some((last, others)) = run.transactions.split_last().filter(|_| now > 0) else {
                return Ok(());
            };
            run.execute(last, &self.transaction(run.header(), last, 0)?)?;
            if run.parent.timestamp < 10 && now >= 10 {
                let info = run
                    .post_state
                    .get_account(&CONTRACT)?
                    .context("no contract")?;
                let code = run.post_state.get_code_by_hash(&info.code_hash)?;
                run.set_account(CONTRACT, Some(info.with_code(code)))?;
                run.set_storage(CONTRACT, U256::ZERO, U256::from(5))?;
            }
            for tx in others {
                run.execute(tx, &self.transaction(run.header(), tx, 0)?)?;
            }
            Ok(())
        }

        fn after_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<Option<Requests>> {
            // What was set is part of the state the EVM reads.
            let slot = (run.evm.overlay_db_mut()).get_storage(&CONTRACT, &U256::ZERO)?;
            let set = run.evm.read_account_info(&CONTRACT)?.is_some();
            assert_eq!(slot, U256::from(if set { 5 } else { 0 }));
            Ok(None)
        }

        fn genesis(&self) -> (Vec<Address>, GenesisOptions<'static>) {
            Default::default()
        }
    }

    #[test]
    fn a_chain_can_order_transactions_and_change_state_between_them() {
        let mut after = state_after(0);
        let code = Bytecode::new_raw(bytes!("600054"));
        let contract = AccountInfo::default().with_nonce(1).with_code(code);
        after.0.insert(CONTRACT, contract);
        let call = |nonce, to| TxLegacy {
            nonce,
            gas_limit: 50_000,
            to: TxKind::Call(to),
            ..Default::default()
        };
        let options = ReplayOptions {
            strict: false,
            ..OPTIONS
        };
        for (parent, now, upgraded) in [(9, 10, true), (10, 11, false)] {
            let mut input = block_of(1, call(1, CONTRACT));
            let first = block_of::<TestState>(1, call(0, RECEIVER)).block.block;
            let block = &mut input.block.block;
            if let (BlockTransactions::Full(txs), BlockTransactions::Full(first)) =
                (&mut block.transactions, first.transactions)
            {
                txs.extend(first);
            }
            block.header.gas_limit = 50_000;
            block.header.timestamp = now;
            input.parent.timestamp = parent;
            let after = after.clone();
            input.post_state = ArchiveState::new(move || {
                Ok(TestState {
                    accounts: after.clone(),
                    ..Default::default()
                })
            });
            let state = TestState {
                accounts: state_after(0),
                ..Default::default()
            };
            let mut replay = Replayer::new(OwnOrderChain, state, options);
            let file = replay.replay(input).unwrap().block_file;
            let gas: Vec<_> = file.txs.iter().map(|tx| tx.gas_used).collect();
            // PUSH1 and a cold SLOAD.
            assert_eq!(gas, [21_000, if upgraded { 23_103 } else { 21_000 }]);
            let changed = file.storage_contracts.contains(&addr_hex(&CONTRACT));
            assert_eq!(changed, upgraded);
        }

        // Leaving transactions out is not an order.
        let mut input = block(1);
        input.block.block.header.timestamp = 0;
        let mut replay = Replayer::new(OwnOrderChain, state_after(0), options);
        let err = replay.replay(input).err().unwrap().to_string();
        assert_eq!(err, "block 1: executed 0 of 1 transactions");
    }

    #[test]
    fn an_account_set_where_none_was_starts_without_storage() {
        // The archive holds 7 in slot 1 of every address.
        let state = TestState {
            accounts: state_after(0),
            slot_1: 7,
            broken: false,
        };
        let input = block(1);
        let post_state = DbRef::new(state.clone());
        let mut db = CacheDB::new(DbRef::new(state));
        let mut run = BlockRun::<TestChain> {
            evm: TestChain.evm(&input.block.block.header, &mut db),
            state: BlockState::new(),
            block: &input.block,
            transactions: &[],
            parent: &input.parent,
            post_state: &post_state,
            executed: ExecutedTransactions::default(),
            format: TestFormat::default(),
            file: BlockFile::default(),
            traces: false,
        };
        let one = U256::from(1);
        for (address, kept) in [(SENDER, 7), (CONTRACT, 0)] {
            run.set_account(address, Some(account(1, 1))).unwrap();
            let slot = run.evm.overlay_db_mut().get_storage(&address, &one);
            assert_eq!(slot.unwrap(), U256::from(kept));
        }
        // Later blocks learn of it.
        let (_, touched, ..) = run.finish();
        assert!(touched.storage[&CONTRACT].wiped);
        assert!(!touched.storage[&SENDER].wiped);
    }

    #[test]
    fn the_format_sees_the_storage_a_transaction_only_read() {
        let mut accounts = state_after(0);
        let code = Bytecode::new_raw(bytes!("600054"));
        let contract = AccountInfo::default().with_nonce(1).with_code(code);
        accounts.0.insert(CONTRACT, contract);
        let state = TestState {
            accounts,
            ..Default::default()
        };
        let call = TxLegacy {
            gas_limit: 30_000,
            to: TxKind::Call(CONTRACT),
            ..Default::default()
        };
        for traces in [true, false] {
            let options = ReplayOptions {
                strict: false,
                traces,
                ..OPTIONS
            };
            let mut replay = Replayer::new(TestChain, state.clone(), options);
            let file = replay.replay(block_of(1, call.clone())).unwrap().block_file;
            let listed = file.storage_contracts.contains(&addr_hex(&CONTRACT));
            assert_eq!(listed, traces);
        }
    }

    #[test]
    fn state_check_accepts_what_no_one_can_read() {
        let address = Address::with_last_byte(9);
        let info = |code_hash| AccountInfo::new(U256::from(1), 0, code_hash, None);
        // The archive writes no code as a zero hash, and kept 7 in slot 1.
        let archive = TestState {
            accounts: Accounts([(address, info(B256::ZERO))].into()),
            slot_1: 7,
            broken: false,
        };
        let check = |code_hash, status, value: u64| {
            let slot = StorageSlot::new_changed(U256::ZERO, U256::from(value));
            let storage = [(U256::from(1), slot)].into_iter().collect();
            let account = BundleAccount::new(None, Some(info(code_hash)), storage, status);
            let mut changes = BundleState::default();
            changes.state.insert(address, account);
            verify_state(
                &changes,
                &Default::default(),
                &archive,
                &Accounts::default(),
                true,
            )
            .unwrap()
            .is_ok()
        };
        let destroyed = AccountStatus::DestroyedChanged;
        assert!(check(KECCAK256_EMPTY, destroyed, 0));
        assert!(!check(KECCAK256_EMPTY, destroyed, 5));
        assert!(!check(KECCAK256_EMPTY, AccountStatus::Changed, 0));
        assert!(check(KECCAK256_EMPTY, AccountStatus::Changed, 7));
        assert!(!check(B256::repeat_byte(1), AccountStatus::Changed, 7));
    }

    /// Holds these slots in every account.
    struct Slots(Vec<(U256, U256)>);

    impl StorageSlots for Slots {
        fn storage_slots(&self, _: Address) -> Result<Option<Vec<(B256, U256)>>> {
            let slots = self.0.iter();
            Ok(Some(
                slots
                    .map(|(slot, value)| (keccak256(slot.to_be_bytes::<32>()), *value))
                    .collect(),
            ))
        }
    }

    #[test]
    fn state_check_finds_storage_that_outlived_a_destroyed_account() {
        let address = Address::with_last_byte(9);
        let info = AccountInfo::new(U256::from(1), 1, B256::repeat_byte(1), None);
        let archive = TestState {
            accounts: Accounts([(address, info.clone())].into()),
            slot_1: 7,
            broken: false,
        };
        let (one, two, seven) = (U256::from(1), U256::from(2), U256::from(7));
        let check = |status, slots: Vec<_>| {
            // Created again, the contract sets slot 1.
            let storage = [(one, StorageSlot::new_changed(U256::ZERO, seven))];
            let storage = storage.into_iter().collect();
            let account =
                BundleAccount::new(Some(info.clone()), Some(info.clone()), storage, status);
            let mut changes = BundleState::default();
            changes.state.insert(address, account);
            let result = verify_state(&changes, &Default::default(), &archive, &Slots(slots), true);
            result.unwrap().map_err(|err| err.to_string())
        };
        let destroyed = AccountStatus::DestroyedChanged;
        assert_eq!(check(destroyed, vec![(one, seven)]), Ok(()));
        let err = check(destroyed, vec![(one, seven), (two, seven)]).unwrap_err();
        assert!(
            err.contains("in 1 places") && err.contains("cleared by the replay"),
            "{err}"
        );
        // An account that was not destroyed keeps its other slots.
        assert_eq!(check(AccountStatus::Changed, vec![(two, seven)]), Ok(()));
    }

    #[test]
    fn an_archive_state_is_opened_once_and_only_when_read() {
        let opened = Arc::new(AtomicUsize::new(0));
        let count = opened.clone();
        let state = ArchiveState::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
            Ok(state_after(1))
        });
        assert_eq!(opened.load(Ordering::Relaxed), 0);
        for address in [SENDER, RECEIVER] {
            assert!(state.get_account(&address).unwrap().is_some());
        }
        assert_eq!(opened.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn outputs_follow_the_options() {
        let options = ReplayOptions {
            traces: false,
            state_diff: false,
            ..OPTIONS
        };
        let mut replay = Replayer::new(TestChain, state_after(0), options);
        let output = replay.replay(block(1)).unwrap();
        assert_eq!(output.block_file.txs.len(), 1);
        assert!(output.block_file.storage_contracts.is_empty());
        assert!(output.state_diff.is_none());

        // An unchanged state root means no diff, whatever the replay changed.
        let mut input = block(1);
        input.parent.state_root = input.block.block.header.state_root;
        let mut replay = Replayer::new(TestChain, state_after(0), OPTIONS);
        assert_eq!(replay.replay(input).unwrap().state_diff, Some(Bytes::new()));
    }
}
