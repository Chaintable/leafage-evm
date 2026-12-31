//! Re-execute a historical BSC mainnet block on top of the archive state of
//! its parent, collecting pipeline traces and events per transaction.
//!
//! The order of state changes mirrors go-bsc `StateProcessor.Process` and
//! `Parlia.Finalize`:
//! 1. block begin: built-in system contract upgrades (before Feynman), the
//!    EIP-2935 history contract on the Prague transition, then the parent
//!    hash write into it once Prague is active;
//! 2. ordinary transactions (with the HertzFix storage patches);
//! 3. finalize: system contract upgrades (from Feynman on), the fees
//!    collected on `0xff..fe` moved to the coinbase, then the system
//!    transactions in block order.
//!
//! Upgraded contract code is taken from the archive state of the block itself
//! instead of embedding go-bsc's bytecode: a system contract only changes code
//! through an upgrade.
//!
//! The result is checked before it is returned (see [`crate::pipeline::replay`]):
//! gas used and receipts root must match the header, and every account and
//! slot the replay changed must equal the archive state of the block.

use super::format::BscFormat;
use super::patches::{self, StoragePatch};
use crate::pipeline::genesis::GenesisOptions;
use crate::pipeline::replay::{ethereum_transaction, normalize_code_hash, BlockRun, ReplayChain};
use alloy::consensus::{transaction::Recovered, Transaction as _, TxEnvelope, TxLegacy};
use alloy::eips::{
    eip2935::{HISTORY_SERVE_WINDOW, HISTORY_STORAGE_ADDRESS},
    eip7685::Requests,
    eip7840::BlobParams,
};
use alloy::primitives::{address, Address, Bytes, TxKind, KECCAK256_EMPTY, U256};
use alloy::rpc::types::{Header, Transaction};
use anyhow::{Context as _, Result};
use evm2::bytecode::Bytecode;
use evm2::config::ExecutionConfig;
use evm2::env::BlockEnvExt;
use evm2::evm::DynDatabase;
use evm2::{AccountInfo, Evm, SpecId, Version};
use leafage_evm_chains::bsc::cas20::{ACTIVATION_REGISTRY, MARKER_CODE, POLICY_REGISTRY};
use leafage_evm_chains::bsc::mainnet::{
    bsc_mainnet_fork_transition, bsc_mainnet_spec_at, BscMainnetHardforks, BSC_MAINNET_CHAIN_ID,
    BSC_MAINNET_GENESIS_ALLOC, BSC_MAINNET_UPGRADABLE_CONTRACTS,
};
use leafage_evm_chains::bsc::{
    bsc_tx_registry, header_milli_timestamp, BscEvmTypes, BscHardforks, BscPrecompiles, BscTxEnv,
};

/// go-bsc `consensus.SystemAddress`: collects the fees of a block until
/// `distributeIncoming` hands them to the coinbase.
const SYSTEM_ADDRESS: Address = address!("fffffffffffffffffffffffffffffffffffffffe");

/// Targets that make a zero-price transaction from the coinbase a system
/// transaction (go-bsc `parlia.systemContracts`).
const SYSTEM_TX_CONTRACTS: [Address; 14] = [
    address!("0000000000000000000000000000000000001000"),
    address!("0000000000000000000000000000000000001001"),
    address!("0000000000000000000000000000000000001002"),
    address!("0000000000000000000000000000000000001003"),
    address!("0000000000000000000000000000000000001006"),
    address!("0000000000000000000000000000000000001007"),
    address!("0000000000000000000000000000000000001004"),
    address!("0000000000000000000000000000000000001005"),
    address!("0000000000000000000000000000000000002000"),
    address!("0000000000000000000000000000000000002002"),
    address!("0000000000000000000000000000000000002004"),
    address!("0000000000000000000000000000000000002005"),
    address!("0000000000000000000000000000000000002006"),
    address!("0000000000000000000000000000000000003000"),
];

#[derive(Clone)]
pub(crate) struct BscPipeline;

impl ReplayChain for BscPipeline {
    type Evm = BscEvmTypes;
    type Format = BscFormat;

    const KEEPS_EMPTY_ACCOUNTS: bool = false;

    fn evm<'a>(&self, header: &Header, db: impl DynDatabase + 'a) -> Evm<'a, BscEvmTypes> {
        let spec = bsc_mainnet_spec_at(header.number, header.timestamp);
        let spec_id = SpecId::from(spec);
        let mut version = Version::new(spec_id);
        version.chain_id = BSC_MAINNET_CHAIN_ID;
        let mut block_env = BlockEnvExt {
            number: U256::from(header.number),
            beneficiary: header.beneficiary,
            timestamp: U256::from(header.timestamp),
            gas_limit: U256::from(header.gas_limit),
            basefee: U256::from(header.base_fee_per_gas.unwrap_or_default()),
            // BSC keeps DIFFICULTY semantics after the merge specs, so feed the
            // difficulty where evm2 reads prevrandao (as reth-bsc does).
            difficulty: header.difficulty,
            prevrandao: header.difficulty,
            ..Default::default()
        };
        if BscMainnetHardforks.is_cancun_active_at_timestamp(header.number, header.timestamp) {
            let excess_blob_gas = header.excess_blob_gas.unwrap_or_default();
            block_env.blob_basefee =
                U256::from(BlobParams::cancun().calc_blob_fee(excess_blob_gas));
        }
        Evm::new_with_execution_config(
            ExecutionConfig::for_spec_and_version(spec, version),
            spec,
            block_env,
            bsc_tx_registry(spec_id),
            db,
            BscPrecompiles::new(spec),
        )
    }

    fn transaction(
        &self,
        header: &Header,
        tx: &Transaction,
        gas_used: u64,
    ) -> Result<Recovered<BscTxEnv>> {
        let mut recovered: Recovered<BscTxEnv> = ethereum_transaction(header, tx, gas_used)?;
        recovered.inner_mut().milli_timestamp = milli_timestamp(header);
        Ok(recovered)
    }

    fn before_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<()> {
        let header = run.header();
        let number = header.number;
        let timestamp = header.timestamp;
        let parent_timestamp = run.parent.timestamp;

        let forks = BscMainnetHardforks;
        let feynman_at_parent = forks.is_feynman_active_at_timestamp(number, parent_timestamp);
        let prague = forks.is_pascal_active_at_timestamp(number, timestamp);
        let prague_transition =
            prague && !forks.is_pascal_active_at_timestamp(number, parent_timestamp);
        let jenner = forks.is_jenner_active_at_timestamp(number, timestamp);
        let jenner_transition =
            jenner && !forks.is_jenner_active_at_timestamp(number, parent_timestamp);

        // 1. block begin
        if !feynman_at_parent {
            upgrade_system_code(run)?;
        }
        if prague_transition {
            let history = run
                .post_state
                .get_account(&HISTORY_STORAGE_ADDRESS)?
                .context("history storage contract missing after the Prague transition")?;
            let code = run.post_state.get_code_by_hash(&history.code_hash)?;
            set_code(run, HISTORY_STORAGE_ADDRESS, code, Some(history.nonce))?;
        }
        if jenner_transition {
            let code = Bytecode::new_raw(Bytes::from_static(&MARKER_CODE));
            set_code(run, ACTIVATION_REGISTRY, code.clone(), None)?;
            set_code(run, POLICY_REGISTRY, code, None)?;
        }
        if prague {
            // EIP-2935 system call: the contract stores the parent hash at
            // `(number - 1) % HISTORY_SERVE_WINDOW`.
            let slot = U256::from((number - 1) % HISTORY_SERVE_WINDOW as u64);
            set_storage(
                run,
                HISTORY_STORAGE_ADDRESS,
                slot,
                U256::from_be_bytes(header.parent_hash.0),
            )?;
        }
        Ok(())
    }

    fn execute_transactions(&self, run: &mut BlockRun<'_, Self>) -> Result<()> {
        let header = run.header();

        // 2. ordinary transactions
        let coinbase = header.beneficiary;
        let mut system_txs = Vec::new();
        for (index, tx) in run.transactions.iter().enumerate() {
            let sender = tx.inner.signer();
            let envelope = tx.inner.inner();
            if is_system_transaction(envelope, sender, coinbase) {
                system_txs.push(tx);
                continue;
            }
            let tx_hash = envelope.tx_hash();
            if let Some(patch) = patches::find(patches::PATCHES_BEFORE_TX, tx_hash) {
                apply_patch(run, patch)?;
            }
            let recovered = self.transaction(header, tx, run.executed.gas_used)?;
            run.execute_at(index, tx, &recovered)?;
            if let Some(patch) = patches::find(patches::PATCHES_AFTER_TX, tx_hash) {
                apply_patch(run, patch)?;
            }
        }

        // 3. finalize
        let feynman_at_parent =
            BscMainnetHardforks.is_feynman_active_at_timestamp(header.number, run.parent.timestamp);
        if feynman_at_parent {
            upgrade_system_code(run)?;
        }
        distribute_incoming(run, coinbase)?;
        for tx in system_txs {
            run.execute(tx, &system_transaction(header, tx)?)?;
        }
        Ok(())
    }

    fn after_transactions(&self, _run: &mut BlockRun<'_, Self>) -> Result<Option<Requests>> {
        Ok(None)
    }

    fn genesis(&self) -> (Vec<Address>, GenesisOptions<'static>) {
        (
            BSC_MAINNET_GENESIS_ALLOC.to_vec(),
            GenesisOptions::default(),
        )
    }
}

fn milli_timestamp(header: &Header) -> Option<u64> {
    Some(header_milli_timestamp(header.timestamp, header.mix_hash))
}

/// The system transaction `tx` to execute. Its gas limit is above that of the block.
fn system_transaction(header: &Header, tx: &Transaction) -> Result<Recovered<BscTxEnv>> {
    let envelope = tx.inner.inner();
    let to = envelope
        .to()
        .context("system transaction without recipient")?;
    let base = TxLegacy {
        chain_id: envelope.chain_id(),
        nonce: envelope.nonce(),
        gas_price: 0,
        gas_limit: envelope.gas_limit(),
        to: TxKind::Call(to),
        value: envelope.value(),
        input: envelope.input().clone(),
    };
    let tx_env = BscTxEnv {
        base: evm2::ethereum::TxEnvelope::Legacy(base),
        is_system_transaction: true,
        milli_timestamp: milli_timestamp(header),
        read_only: false,
    };
    Ok(Recovered::new_unchecked(tx_env, tx.inner.signer()))
}

/// go-bsc `Parlia.IsSystemTransaction`.
fn is_system_transaction(tx: &TxEnvelope, sender: Address, coinbase: Address) -> bool {
    sender == coinbase
        && tx.max_fee_per_gas() == 0
        && tx.to().is_some_and(|to| SYSTEM_TX_CONTRACTS.contains(&to))
}

/// Apply the built-in upgrades of the system contracts, if the block activates a fork.
fn upgrade_system_code(run: &mut BlockRun<'_, BscPipeline>) -> Result<()> {
    let header = run.header();
    if !bsc_mainnet_fork_transition(header.number, run.parent.timestamp, header.timestamp) {
        return Ok(());
    }
    for (address, code) in changed_system_code(run)? {
        set_code(run, address, code, None)?;
    }
    Ok(())
}

/// System contracts whose code differs between the parent and the block.
fn changed_system_code(run: &mut BlockRun<'_, BscPipeline>) -> Result<Vec<(Address, Bytecode)>> {
    let mut changed = Vec::new();
    for address in BSC_MAINNET_UPGRADABLE_CONTRACTS {
        let before = (run.evm.read_account_info(&address)?).map(|info| info.code_hash);
        let Some(after) = run.post_state.get_account(&address)? else {
            continue;
        };
        if normalize_code_hash(before.unwrap_or(KECCAK256_EMPTY))
            == normalize_code_hash(after.code_hash)
        {
            continue;
        }
        changed.push((address, run.post_state.get_code_by_hash(&after.code_hash)?));
    }
    Ok(changed)
}

fn set_code(
    run: &mut BlockRun<'_, BscPipeline>,
    address: Address,
    code: Bytecode,
    nonce: Option<u64>,
) -> Result<()> {
    let mut info = run.evm.read_account_info(&address)?.unwrap_or_default();
    info.set_code(code);
    if let Some(nonce) = nonce {
        info.nonce = nonce;
    }
    set_info(run, address, info)
}

/// EIP-161: an account left empty is deleted.
fn set_info(
    run: &mut BlockRun<'_, BscPipeline>,
    address: Address,
    info: AccountInfo,
) -> Result<()> {
    run.set_account(address, (!info.is_empty()).then_some(info))
}

fn set_storage(
    run: &mut BlockRun<'_, BscPipeline>,
    address: Address,
    slot: U256,
    value: U256,
) -> Result<()> {
    if run.evm.read_account_info(&address)?.is_none() {
        run.set_account(address, Some(AccountInfo::default()))?;
    }
    run.set_storage(address, slot, value)
}

fn apply_patch(run: &mut BlockRun<'_, BscPipeline>, patch: &StoragePatch) -> Result<()> {
    for (slot, value) in patch.slots() {
        set_storage(run, patch.address, slot, value)?;
    }
    Ok(())
}

/// The balance part of go-bsc `distributeIncoming`. Moving all of it
/// before the first system transaction is equivalent: nothing executed
/// in between reads either balance.
fn distribute_incoming(run: &mut BlockRun<'_, BscPipeline>, coinbase: Address) -> Result<()> {
    let Some(mut system) = run.evm.read_account_info(&SYSTEM_ADDRESS)? else {
        return Ok(());
    };
    if system.balance.is_zero() {
        return Ok(());
    }
    let fees = std::mem::take(&mut system.balance);
    set_info(run, SYSTEM_ADDRESS, system)?;
    let mut validator = run.evm.read_account_info(&coinbase)?.unwrap_or_default();
    validator.balance += fees;
    set_info(run, coinbase, validator)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_transaction_needs_coinbase_zero_price_and_system_target() {
        use alloy::consensus::{Signed, TxLegacy};
        use alloy::primitives::Signature;
        let coinbase = Address::with_last_byte(7);
        let tx = |to: Address, gas_price: u128| {
            TxEnvelope::Legacy(Signed::new_unhashed(
                TxLegacy {
                    to: to.into(),
                    gas_price,
                    ..Default::default()
                },
                Signature::test_signature(),
            ))
        };
        let validator = SYSTEM_TX_CONTRACTS[0];
        assert!(is_system_transaction(&tx(validator, 0), coinbase, coinbase));
        assert!(!is_system_transaction(
            &tx(validator, 1),
            coinbase,
            coinbase
        ));
        assert!(!is_system_transaction(
            &tx(validator, 0),
            Address::ZERO,
            coinbase
        ));
        // TokenManager is upgradable but not a system transaction target.
        let token_manager = address!("0000000000000000000000000000000000001008");
        assert!(!is_system_transaction(
            &tx(token_manager, 0),
            coinbase,
            coinbase
        ));
    }

    /// The system address of the genesis alloc is empty. An archive that still holds it passes
    /// the state check after a block paid it a fee and emptied it again, and the state diff does
    /// not list it.
    #[test]
    fn an_empty_system_account_counts_as_absent() {
        use crate::pipeline::blocks::FetchedBlock;
        use crate::pipeline::build::receipt_envelope;
        use crate::pipeline::chain::{ReplayOptions, StorageSlots};
        use crate::pipeline::replay::{ArchiveState, ReplayBlock, Replayer};
        use alloy::consensus::{
            proofs::calculate_receipt_root, transaction::TransactionInfo, Signed, TxLegacy,
        };
        use alloy::primitives::{keccak256, Signature, B256};
        use alloy::rlp::Decodable;
        use alloy::rpc::types::BlockTransactions;
        use evm2::bytecode::Bytecode;
        use evm2::evm::DatabaseRef;
        use evm2::TxResult;
        use leafage_evm_types::BlockStorageDiff;
        use std::collections::BTreeMap;
        use std::convert::Infallible;

        #[derive(Clone, Default)]
        struct Accounts(BTreeMap<Address, AccountInfo>);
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
        impl StorageSlots for Accounts {
            fn storage_slots(&self, _: Address) -> Result<Option<Vec<(B256, U256)>>> {
                Ok(Some(vec![]))
            }
        }

        let sender = Address::with_last_byte(1);
        let coinbase = Address::with_last_byte(7);
        let state = |accounts: &[(Address, u64, u64)]| {
            let accounts = accounts.iter().map(|(address, nonce, balance)| {
                let info = AccountInfo::default().with_nonce(*nonce);
                let balance = U256::from(*balance);
                (*address, AccountInfo { balance, ..info })
            });
            Accounts(accounts.collect())
        };
        let parent_state = state(&[(sender, 0, 21_000), (SYSTEM_ADDRESS, 0, 0)]);
        let post_state = state(&[
            (sender, 1, 0),
            (SYSTEM_ADDRESS, 0, 0),
            (coinbase, 0, 21_000),
        ]);

        let tx = TxLegacy {
            gas_price: 1,
            gas_limit: 21_000,
            to: Address::repeat_byte(9).into(),
            ..Default::default()
        };
        let signed = Signed::new_unhashed(tx, Signature::test_signature());
        let tx = Transaction::from_transaction(
            Recovered::new_unchecked(TxEnvelope::Legacy(signed), sender),
            TransactionInfo::default(),
        );
        let receipt = TxResult::<BscEvmTypes> {
            status: true,
            total_gas_spent: 21_000,
            ..Default::default()
        };
        let mut block: alloy::rpc::types::Block = Default::default();
        block.header.number = 2;
        block.header.beneficiary = coinbase;
        block.header.gas_limit = 30_000;
        block.header.gas_used = 21_000;
        block.header.receipts_root =
            calculate_receipt_root(&[receipt_envelope(Default::default(), &receipt, 21_000)]);
        block.header.state_root = B256::repeat_byte(2);
        block.transactions = BlockTransactions::Full(vec![tx]);
        let parent = Header {
            inner: alloy::consensus::Header {
                number: 1,
                ..Default::default()
            },
            ..Default::default()
        };

        let options = ReplayOptions {
            strict: true,
            check_state: true,
            state_diff: true,
            traces: false,
        };
        let output = Replayer::new(BscPipeline, parent_state, options)
            .replay(ReplayBlock {
                parent,
                post_state: ArchiveState::new(move || Ok(post_state.clone())),
                post_slots: Box::new(Accounts::default()),
                parent_state: Box::new(Accounts::default()),
                block: FetchedBlock {
                    block,
                    ommers: vec![],
                },
            })
            .unwrap();
        let diff = BlockStorageDiff::decode(&mut output.state_diff.unwrap().as_ref()).unwrap();
        assert_eq!(diff.deleted_accounts, Vec::<B256>::new());
        let mut changed: Vec<_> = diff.new_accounts.iter().map(|a| a.address).collect();
        changed.sort();
        let mut expected = vec![keccak256(sender), keccak256(coinbase)];
        expected.sort();
        assert_eq!(changed, expected);
    }
}
