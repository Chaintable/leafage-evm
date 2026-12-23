use alloy::{
    consensus::{transaction::Recovered, TxLegacy},
    primitives::{address, keccak256, Address, Bytes, TxKind, B256, U256},
    sol,
    sol_types::SolCall,
};
use evm2::{
    bytecode::Bytecode,
    env::BlockEnvExt,
    ethereum::TxEnvelope,
    evm::{Database, Db, DynDatabase, InMemoryDB},
    registry::HandlerError,
    AccountInfo, NoopInspector, SpecId, Version,
};
use leafage_evm_chains::arc::{
    arc_execution_config, arc_tx_registry, new_arc_evm, ArcChainConfig, ArcEvmTypes, ArcInspector,
    ArcPrecompiles, ARC_MAINNET_CHAIN_ID, ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET,
};
use std::{cell::Cell, rc::Rc};

const ACCOUNTING: Address = address!("1800000000000000000000000000000000000002");
const WRAPPER: Address = address!("000000000000000000000000000000000000ca11");
const CALLER: Address = address!("000000000000000000000000000000000000ca12");
const SOURCE: Address = address!("000000000000000000000000000000000000ca13");
const TARGET: Address = address!("000000000000000000000000000000000000dead");
sol! { function getGasValues(uint64 blockNumber) external; }

#[derive(Debug)]
struct ReadFailure;
impl std::fmt::Display for ReadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("injected accounting storage read failure")
    }
}
impl std::error::Error for ReadFailure {}
struct FaultDb {
    inner: InMemoryDB,
    fail: bool,
    fail_account: Option<Address>,
    failures: Rc<Cell<usize>>,
}
impl FaultDb {
    fn failure<T>(&self) -> Result<T, ReadFailure> {
        self.failures.set(self.failures.get() + 1);
        Err(ReadFailure)
    }
}
impl Database for FaultDb {
    type Error = ReadFailure;
    fn get_account(&mut self, a: &Address) -> Result<Option<AccountInfo>, ReadFailure> {
        if self.fail_account == Some(*a) {
            return self.failure();
        }
        Ok(DynDatabase::get_account(&mut self.inner, a).unwrap())
    }
    fn get_code_by_hash(&mut self, h: &B256) -> Result<Bytecode, ReadFailure> {
        Ok(DynDatabase::get_code_by_hash(&mut self.inner, h).unwrap())
    }
    fn get_block_hash(&mut self, n: &U256) -> Result<B256, ReadFailure> {
        Ok(DynDatabase::get_block_hash(&mut self.inner, n).unwrap())
    }
    fn get_storage(&mut self, a: &Address, k: &U256) -> Result<U256, ReadFailure> {
        if self.fail && *a == ACCOUNTING {
            return self.failure();
        }
        Ok(DynDatabase::get_storage(&mut self.inner, a, k).unwrap())
    }
}

fn contract(balance: u64, code: Vec<u8>) -> AccountInfo {
    AccountInfo {
        balance: U256::from(balance),
        nonce: 1,
        code_hash: keccak256(&code),
        code: Some(Bytecode::new_raw(code.into())),
        ..Default::default()
    }
}

fn funded(balance: u64) -> AccountInfo {
    AccountInfo {
        balance: U256::from(balance),
        ..Default::default()
    }
}

/// Runs a call from `CALLER` in the mainnet block at `timestamp`, and passes the result to
/// `check` with the EVM.
fn run(
    timestamp: u64,
    db: FaultDb,
    (target, data): (Address, Bytes),
    inspect: bool,
    check: impl FnOnce(
        Result<evm2::TxResult<ArcEvmTypes>, HandlerError>,
        &mut evm2::Evm<'static, ArcEvmTypes>,
    ),
) {
    let mut version = Version::new(SpecId::OSAKA);
    version.chain_id = ARC_MAINNET_CHAIN_ID;
    let block = BlockEnvExt {
        number: U256::ONE,
        timestamp: U256::from(timestamp),
        gas_limit: U256::from(30_000_000),
        ..Default::default()
    };
    let flags = ArcChainConfig::mainnet().hardforks().flags_at(1, timestamp);
    let config = arc_execution_config(flags, version);
    let mut evm = new_arc_evm(
        flags,
        config,
        block,
        arc_tx_registry(),
        Db::new(db),
        ArcPrecompiles::new(flags),
    );
    let tx = TxLegacy {
        chain_id: Some(ARC_MAINNET_CHAIN_ID),
        gas_limit: 200_000,
        to: TxKind::Call(target),
        input: data,
        ..Default::default()
    };
    let tx = Recovered::new_unchecked(TxEnvelope::Legacy(tx), CALLER);
    let mut inspector = ArcInspector::new(NoopInspector::default());
    let result = if inspect {
        evm.transact_with_inspector(&tx, &mut inspector)
    } else {
        evm.transact(&tx)
    }
    .map(|executed| executed.commit());
    check(result, &mut evm);
}

#[test]
fn precompile_db_failure_must_abort_outer_transaction() {
    // Forward calldata, then return the CALL success bit. No mock precompile is installed.
    // Write storage and emit a log before the call, so a fatal child error must
    // also discard changes already made by the outer contract.
    let mut code = vec![
        0x60, 0x2a, 0x5f, 0x55, 0x5f, 0x5f, 0xa0, 0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x5f, 0x36, 0x5f,
        0x5f, 0x73,
    ];
    code.extend_from_slice(ACCOUNTING.as_slice());
    code.extend_from_slice(&[0x5a, 0xf1, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]);
    for (fail, inspect) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut db = InMemoryDB::default();
        db.insert_account_info(&CALLER, funded(1_000_000));
        db.insert_account_info(&WRAPPER, contract(0, code.clone()));
        db.insert_account_info(&ACCOUNTING, contract(0, vec![0xef]));
        let failures = Rc::new(Cell::new(0));
        let db = FaultDb {
            inner: db,
            fail,
            fail_account: None,
            failures: failures.clone(),
        };
        let data = getGasValuesCall { blockNumber: 1 }.abi_encode().into();
        run(1789052400, db, (WRAPPER, data), inspect, |result, evm| {
            let mut slot = |address, key| {
                let slot = evm.state_mut().storage_slot(&address, key);
                slot.unwrap().current()
            };
            if fail {
                assert_eq!(failures.get(), 1);
                assert!(
                    matches!(&result, Err(HandlerError::Fatal(error)) if error.to_string().contains("ReadFailure")),
                    "{result:?}"
                );
                assert_eq!(slot(WRAPPER, U256::ZERO), U256::ZERO);
                assert!(evm.logs().is_empty());
            } else {
                let result = result.unwrap();
                assert!(result.is_success());
                assert_eq!(result.logs.len(), 1);
                assert_eq!(slot(WRAPPER, U256::ZERO), U256::from(42));
                assert_eq!(U256::from_be_slice(&result.output), U256::ONE);
            }
        });
    }
}

#[test]
fn selfdestruct_target_db_failure_returns_database_error() {
    // SELFDESTRUCT(TARGET) from a funded contract; the opcode performs TARGET's first load.
    let mut code = vec![0x73];
    code.extend_from_slice(TARGET.as_slice());
    code.push(0xff);
    let activation = ARC_ZERO8_HARDFORK_TIMESTAMP_ACTIVATION_MAINNET;
    for timestamp in [activation - 1, activation] {
        for inspect in [false, true] {
            let mut db = InMemoryDB::default();
            db.insert_account_info(&CALLER, funded(1_000_000));
            db.insert_account_info(&SOURCE, contract(100, code.clone()));
            let failures = Rc::new(Cell::new(0));
            let db = FaultDb {
                inner: db,
                fail: false,
                fail_account: Some(TARGET),
                failures: failures.clone(),
            };
            run(
                timestamp,
                db,
                (SOURCE, Bytes::new()),
                inspect,
                |result, _| {
                    assert_eq!(failures.get(), 1);
                    assert!(
                        matches!(&result, Err(HandlerError::Database(error)) if error.to_string().contains("injected accounting storage read failure")),
                        "timestamp {timestamp}, inspect {inspect}: {result:?}"
                    );
                },
            );
        }
    }
}
