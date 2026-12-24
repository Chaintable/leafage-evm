//! Shared fixtures of the Arc EVM tests.

use super::{
    arc_execution_config, arc_tx_registry, new_arc_evm, opcode::before_call, ArcEvmTypes,
    ArcPrecompiles,
};
use crate::arc::{
    ArcChainConfig, ArcForkActivation, ArcHardforkFlags, ArcHardforkSchedule, ARC_MAINNET_CHAIN_ID,
};
use alloy::{
    consensus::{transaction::Recovered, TxLegacy},
    primitives::{address, keccak256, Address, Bytes, TxKind, U256},
};
use evm2::{
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::TxEnvelope,
    evm::{DynDatabase, InMemoryDB},
    interpreter::{Host, Message, MessageExt, MessageKind, MessageResult},
    AccountInfo, Evm, EvmFeatures, SpecId, TxResult, Version,
};

pub(super) type ArcEvm = Evm<'static, ArcEvmTypes>;

/// A block before Zero7.
pub(super) const PRE_ZERO7: u64 = 1;

pub(super) fn block_env(timestamp: u64) -> BlockEnvExt {
    BlockEnvExt {
        number: U256::ONE,
        timestamp: U256::from(timestamp),
        gas_limit: U256::from(30_000_000),
        ..Default::default()
    }
}

pub(super) fn mainnet_flags(timestamp: u64) -> ArcHardforkFlags {
    ArcChainConfig::mainnet().hardforks().flags_at(1, timestamp)
}

/// Only the chosen hardforks, without the ones before them.
pub(super) fn only_flags(zero7: bool, zero8: bool) -> ArcHardforkFlags {
    let activation = |active| {
        if active {
            ArcForkActivation::Block(0)
        } else {
            ArcForkActivation::Never
        }
    };
    ArcHardforkSchedule::new(
        ArcForkActivation::Never,
        ArcForkActivation::Never,
        ArcForkActivation::Never,
        ArcForkActivation::Never,
        activation(zero7),
        activation(zero8),
        ArcForkActivation::Never,
    )
    .flags_at(0, 0)
}

pub(super) fn evm_with(
    flags: ArcHardforkFlags,
    block: BlockEnvExt,
    disabled_features: EvmFeatures,
    db: impl DynDatabase + 'static,
) -> ArcEvm {
    let mut version = Version::new(SpecId::OSAKA);
    version.chain_id = ARC_MAINNET_CHAIN_ID;
    version.features.remove(disabled_features);
    new_arc_evm(
        flags,
        arc_execution_config(flags, version),
        block,
        arc_tx_registry(),
        db,
        ArcPrecompiles::new(flags),
    )
}

/// An EVM for the mainnet block at `timestamp`.
pub(super) fn arc_evm_at(timestamp: u64, db: impl DynDatabase + 'static) -> ArcEvm {
    evm_with(
        mainnet_flags(timestamp),
        block_env(timestamp),
        EvmFeatures::empty(),
        db,
    )
}

pub(super) fn tx(
    caller: Address,
    kind: TxKind,
    value: U256,
    input: Bytes,
    gas_limit: u64,
    nonce: u64,
) -> Recovered<TxEnvelope> {
    let tx = TxLegacy {
        chain_id: Some(ARC_MAINNET_CHAIN_ID),
        nonce,
        gas_limit,
        to: kind,
        value,
        input,
        ..Default::default()
    };
    Recovered::new_unchecked(TxEnvelope::Legacy(tx), caller)
}

pub(super) fn call_tx(caller: Address, target: Address, gas_limit: u64) -> Recovered<TxEnvelope> {
    let kind = TxKind::Call(target);
    tx(caller, kind, U256::ZERO, Bytes::new(), gas_limit, 0)
}

pub(super) fn commit(evm: &mut ArcEvm, tx: &Recovered<TxEnvelope>) -> TxResult<ArcEvmTypes> {
    evm.transact(tx).expect("valid transaction").commit()
}

/// A call message as the CALL opcode builds it.
pub(super) fn message(
    caller: Address,
    target: Address,
    input: Bytes,
    value: U256,
    gas_limit: u64,
) -> Message<ArcEvmTypes> {
    MessageExt {
        kind: MessageKind::Call,
        depth: 1,
        gas_limit,
        destination: target,
        call_target: target,
        code_address: target,
        caller,
        input: input.into(),
        value,
        ..MessageExt::default()
    }
}

/// Executes a message like the call opcodes do, outside a transaction.
pub(super) fn execute(
    evm: &mut ArcEvm,
    mut message: Message<ArcEvmTypes>,
) -> MessageResult<ArcEvmTypes> {
    if matches!(message.kind, MessageKind::Call | MessageKind::StaticCall) {
        before_call(evm, &mut message).expect("no database error");
    }
    Host::execute_message(evm, &mut message).expect("no database error")
}

/// An empty chain with the accounts the genesis block has at the precompile addresses.
pub(super) fn genesis_db() -> InMemoryDB {
    let mut db = InMemoryDB::default();
    for index in 0..=4 {
        let mut address = address!("1800000000000000000000000000000000000000");
        address.0[19] = index;
        insert_contract(&mut db, address, 0, Bytes::from_static(&[0xef]));
    }
    db
}

pub(super) fn insert_balance(db: &mut InMemoryDB, address: Address, balance: u64) {
    let balance = U256::from(balance);
    db.insert_account_info(
        &address,
        AccountInfo {
            balance,
            ..Default::default()
        },
    );
}

pub(super) fn insert_contract(
    db: &mut InMemoryDB,
    address: Address,
    balance: u64,
    code: impl Into<Bytes>,
) {
    let code = code.into();
    db.insert_account_info(
        &address,
        AccountInfo {
            balance: U256::from(balance),
            nonce: 1,
            code_hash: keccak256(&code),
            code: Some(Bytecode::new_raw(code)),
            ..Default::default()
        },
    );
}

pub(super) fn storage(evm: &mut ArcEvm, address: Address, slot: U256) -> U256 {
    let slot = evm.state_mut().storage_slot(&address, slot);
    slot.expect("in-memory storage read").current()
}

pub(super) fn is_slot_warm(evm: &mut ArcEvm, address: Address, slot: U256) -> bool {
    let slot = evm.state_mut().storage_slot(&address, slot);
    slot.expect("in-memory storage read").is_warm()
}

pub(super) fn balance(evm: &mut ArcEvm, address: Address) -> U256 {
    let account = evm.state_mut().account(&address);
    account.expect("in-memory account read").balance()
}
